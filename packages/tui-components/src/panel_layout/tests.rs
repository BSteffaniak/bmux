use std::cell::RefCell;

use bmux_keyboard::{KeyCode, KeyStroke, Modifiers};
use bmux_tui::buffer::Buffer;
use bmux_tui::component::{Component, Constraints, EventCx, LayoutCx, LayoutNode};
use bmux_tui::composition::TextBlock;
use bmux_tui::event::{Event, MouseButton, MouseEvent, MouseEventKind};
use bmux_tui::frame::Frame;
use bmux_tui::geometry::{Point, Rect, Size as CellSize};
use bmux_tui::paint::PaintCx;

use super::*;
use crate::panel_chrome::PanelShape;
use crate::panel_group::{PanelDividerMode, PanelGroupAxis};

fn rects(arrangement: &Arrangement<&'static str>) -> Vec<(&'static str, Rect)> {
    arrangement
        .panels
        .iter()
        .map(|panel| (panel.key, panel.rect))
        .collect()
}

fn gap() -> PanelLayoutOptions {
    PanelLayoutOptions {
        divider_mode: PanelDividerMode::Gap,
        ..PanelLayoutOptions::default()
    }
}

fn three() -> PanelLayout<&'static str> {
    PanelLayout::new(row([
        panel("a").size(Size::cells(10)),
        panel("b").fill(),
        panel("c").size(Size::cells(10)),
    ]))
    .with_options(gap())
}

#[test]
fn rows_split_cells_shares_and_weights() {
    let layout = PanelLayout::new(row([
        panel("a").size(Size::cells(10)),
        column([panel("b"), panel("c").size(Size::weight(3))]).size(Size::percent(50)),
        panel("d"),
    ]))
    .with_options(gap());
    let arrangement = layout.arrange(Rect::new(0, 0, 42, 9));
    assert_eq!(
        rects(&arrangement),
        [
            ("a", Rect::new(0, 0, 10, 9)),
            ("b", Rect::new(11, 0, 20, 2)),
            ("c", Rect::new(11, 3, 20, 6)),
            ("d", Rect::new(32, 0, 10, 9)),
        ]
    );
    assert_eq!(arrangement.dividers.len(), 3);
}

#[test]
fn closing_hides_in_place_and_reopening_restores() {
    let mut layout = three();
    let area = Rect::new(0, 0, 32, 5);
    layout.close(&"a").expect("closable");
    assert_eq!(
        rects(&layout.arrange(area)),
        [
            ("b", Rect::new(0, 0, 21, 5)),
            ("c", Rect::new(22, 0, 10, 5))
        ]
    );
    assert_eq!(layout.closed_panels(), ["a"]);
    layout.reopen(&"a").expect("closed");
    assert_eq!(
        rects(&layout.arrange(area)),
        [
            ("a", Rect::new(0, 0, 10, 5)),
            ("b", Rect::new(11, 0, 10, 5)),
            ("c", Rect::new(22, 0, 10, 5)),
        ]
    );
    assert_eq!(
        layout.drain_events(),
        [
            PanelEvent::Closed("a"),
            PanelEvent::Focused(Some("b")),
            PanelEvent::Reopened("a"),
        ]
    );
}

#[test]
fn unclosable_and_requested_closes() {
    let mut layout = three()
        .with_spec(&"a", PanelSpec::new().closable(false))
        .with_spec(&"c", PanelSpec::new().on_close(CloseBehavior::Request));
    assert_eq!(layout.close(&"a"), Err(PanelRefusal::NotClosable));
    layout.close(&"c").expect("requested");
    assert!(layout.is_open(&"c"));
    assert_eq!(layout.drain_events(), [PanelEvent::CloseRequested("c")]);
}

#[test]
fn absent_panels_keep_their_place_but_are_not_closed() {
    let mut layout = three();
    layout.retain_present([&"a", &"c"]);
    let area = Rect::new(0, 0, 32, 5);
    assert_eq!(
        rects(&layout.arrange(area)),
        [
            ("a", Rect::new(0, 0, 10, 5)),
            ("c", Rect::new(11, 0, 21, 5))
        ]
    );
    assert_eq!(layout.closed_panels(), Vec::<&str>::new());
    layout.set_present(&"b", true);
    assert_eq!(layout.arrange(area).panels.len(), 3);
}

#[test]
fn minimized_panels_collapse_and_free_room_for_the_fill() {
    let mut layout = three();
    layout.set_minimized(&"a", true).expect("minimizable");
    let arrangement = layout.arrange(Rect::new(0, 0, 32, 5));
    let strip = layout.options().strip_width;
    assert_eq!(arrangement.panels[0].shape, PanelShape::Strip);
    assert_eq!(arrangement.panels[0].rect.width, strip);
    assert_eq!(arrangement.panels[1].rect.width, 32 - strip - 2 - 10);
    assert!(!arrangement.dividers[0].resizable);
    assert!(arrangement.dividers[1].resizable);
}

#[test]
fn keep_one_expanded_refuses_minimizing_the_last() {
    let mut layout =
        PanelLayout::new(column([panel("a"), panel("b")]).keep_one_expanded()).with_options(gap());
    layout
        .set_minimized(&"a", true)
        .expect("another is expanded");
    assert_eq!(
        layout.set_minimized(&"b", true),
        Err(PanelRefusal::KeepOneExpanded)
    );
    let arrangement = layout.arrange(Rect::new(0, 0, 20, 10));
    assert_eq!(arrangement.panels[0].shape, PanelShape::Row);
    assert_eq!(arrangement.panels[0].rect.height, 1);
}

#[test]
fn a_nested_group_with_every_panel_minimized_collapses_in_its_parent() {
    let mut layout = PanelLayout::new(row([column([panel("a"), panel("b")]), panel("c").fill()]))
        .with_options(gap());
    layout.set_minimized(&"a", true).expect("minimize a");
    layout.set_minimized(&"b", true).expect("minimize b");
    let arrangement = layout.arrange(Rect::new(0, 0, 40, 10));
    let strip = layout.options().strip_width;
    assert_eq!(arrangement.panels[0].shape, PanelShape::Strip);
    assert_eq!(arrangement.panels[0].rect.width, strip);
    assert_eq!(arrangement.panels[1].shape, PanelShape::Strip);
    assert_eq!(arrangement.panels[2].rect.width, 40 - strip - 1);
}

#[test]
fn maximized_panels_are_laid_out_alone() {
    let mut layout = three();
    layout.set_minimized(&"c", true).expect("minimize");
    layout.toggle_maximize(&"c").expect("maximize");
    assert!(!layout.is_minimized(&"c"));
    assert_eq!(layout.focused(), Some(&"c"));
    let arrangement = layout.arrange(Rect::new(0, 0, 32, 5));
    assert_eq!(rects(&arrangement), [("c", Rect::new(0, 0, 32, 5))]);
    assert_eq!(arrangement.maximized, Some("c"));
    assert_eq!(arrangement.panels[0].shape, PanelShape::Maximized);
    assert_eq!(layout.toggle_maximize(&"c"), Ok(false));
}

#[test]
fn reveal_undoes_whatever_hides_a_panel() {
    let mut layout = three();
    layout.close(&"a").expect("close");
    layout.set_minimized(&"c", true).expect("minimize");
    layout.toggle_maximize(&"b").expect("maximize");
    layout.reveal(&"a").expect("present");
    assert!(layout.is_open(&"a"));
    assert_eq!(layout.maximized(), None);
    assert_eq!(layout.focused(), Some(&"a"));
    layout.reveal(&"c").expect("present");
    assert!(!layout.is_minimized(&"c"));
}

#[test]
fn height_rules_hide_panels_in_short_layouts() {
    let layout = PanelLayout::new(column([panel("main").fill(), panel("dock")]))
        .with_spec(
            &"dock",
            PanelSpec::new()
                .hide_below_height(20)
                .fallback(Fallback::Overlay),
        )
        .with_options(gap());
    let short = layout.arrange(Rect::new(0, 0, 40, 10));
    assert_eq!(rects(&short), [("main", Rect::new(0, 0, 40, 10))]);
    assert_eq!(short.overlays, ["dock"]);
    let tall = layout.arrange(Rect::new(0, 0, 40, 30));
    assert_eq!(tall.panels.len(), 2);
}

#[test]
fn dragging_a_share_lands_on_the_exact_cell() {
    let mut layout = PanelLayout::new(row([
        panel("list").fill(),
        panel("explain").size(Size::percent(40)),
    ]))
    .with_options(gap());
    let area = Rect::new(0, 0, 141, 5);
    for target in 30..110_u16 {
        let before = layout.arrange_in(area).panels[1].rect.width;
        layout
            .resize_divider(0, i32::from(before) - i32::from(target))
            .expect("resizable");
        assert_eq!(layout.arrange_in(area).panels[1].rect.width, target);
    }
}

#[test]
fn side_by_side_dividers_can_overlay_the_other_border() {
    let layout = PanelLayout::new(row([
        panel("a").size(Size::cells(10)),
        column([panel("b"), panel("c")]).fill(),
    ]))
    .with_options(PanelLayoutOptions {
        side_by_side_overlay: Some((0, 1)),
        ..PanelLayoutOptions::default()
    });
    let arrangement = layout.arrange(Rect::new(0, 0, 30, 10));
    let rects: Vec<Rect> = arrangement
        .dividers
        .iter()
        .map(|divider| divider.rect)
        .collect();
    // Side by side: the right panel's first column. Stacked: the upper panel's last row.
    assert_eq!(rects, [Rect::new(10, 0, 1, 10), Rect::new(10, 4, 20, 1)]);
}

#[test]
fn set_size_changes_a_members_size() {
    let mut layout = three();
    layout.drain_events();
    layout
        .set_size(&"a", Size::cells(14))
        .expect("in the layout");
    assert_eq!(layout.drain_events(), [PanelEvent::Resized]);
    layout
        .set_size(&"a", Size::cells(14))
        .expect("in the layout");
    assert_eq!(layout.drain_events(), []);
    let arrangement = layout.arrange(Rect::new(0, 0, 42, 5));
    assert_eq!(arrangement.panels[0].rect, Rect::new(0, 0, 14, 5));
    assert_eq!(
        layout.set_size(&"zzz", Size::cells(1)),
        Err(PanelRefusal::Unknown)
    );
}

#[test]
fn width_rules_hide_panels_and_report_overlays() {
    let mut layout = three()
        .with_spec(&"a", PanelSpec::new().hide_below(30))
        .with_spec(
            &"c",
            PanelSpec::new()
                .priority(1)
                .min_width(10)
                .fallback(Fallback::Overlay),
        )
        .with_spec(&"b", PanelSpec::new().min_width(10));
    let arrangement = layout.arrange(Rect::new(0, 0, 20, 5));
    assert_eq!(rects(&arrangement), [("b", Rect::new(0, 0, 20, 5))]);
    assert_eq!(arrangement.pushed_out, ["a", "c"]);
    assert_eq!(arrangement.overlays, ["c"]);
    layout.set_options(PanelLayoutOptions {
        focus_only_below: Some(40),
        ..gap()
    });
    layout.focus(&"c").expect("open");
    let arrangement = layout.arrange(Rect::new(0, 0, 35, 5));
    assert!(arrangement.focus_only);
    assert_eq!(rects(&arrangement), [("c", Rect::new(0, 0, 35, 5))]);
}

#[test]
fn narrow_groups_stack_with_their_stacked_sizes() {
    let layout = PanelLayout::new(
        row([
            panel("a").size(Size::cells(30)),
            panel("b").stacked_size(Size::weight(2)),
        ])
        .stack_below(50),
    )
    .with_options(gap());
    assert_eq!(
        rects(&layout.arrange(Rect::new(0, 0, 40, 10))),
        [("a", Rect::new(0, 0, 40, 3)), ("b", Rect::new(0, 4, 40, 6))]
    );
    assert_eq!(
        rects(&layout.arrange(Rect::new(0, 0, 60, 10))),
        [
            ("a", Rect::new(0, 0, 30, 10)),
            ("b", Rect::new(31, 0, 29, 10))
        ]
    );
}

#[test]
fn dividers_resize_neighbours_in_their_own_units() {
    let mut layout = three();
    layout.arrange_in(Rect::new(0, 0, 32, 5));
    layout.resize_divider(0, 3).expect("resizable");
    assert_eq!(
        rects(&layout.arrange(Rect::new(0, 0, 32, 5))),
        [
            ("a", Rect::new(0, 0, 13, 5)),
            ("b", Rect::new(14, 0, 7, 5)),
            ("c", Rect::new(22, 0, 10, 5)),
        ]
    );
    let Node::Group(group) = layout.root() else {
        panic!("a group");
    };
    assert_eq!(group.members()[0].requested(), Size::Cells(13));
    assert_eq!(layout.drain_events(), [PanelEvent::Resized]);
}

#[test]
fn resizing_by_key_moves_the_edge_toward_the_neighbour() {
    let mut layout = three();
    layout.arrange_in(Rect::new(0, 0, 32, 5));
    layout
        .resize(&"c", None, 2)
        .expect("the last panel moves the edge before it");
    assert_eq!(
        layout.arrange(Rect::new(0, 0, 32, 5)).panels[2].rect,
        Rect::new(20, 0, 12, 5)
    );
    layout.reset_size(&"c").expect("default");
    assert_eq!(
        layout.arrange(Rect::new(0, 0, 32, 5)).panels[2].rect.width,
        10
    );
}

#[test]
fn swapping_exchanges_places_and_sizes() {
    let mut layout = three();
    layout
        .move_panel(&"a", &Target::Swap("c"))
        .expect("movable");
    let arrangement = layout.arrange(Rect::new(0, 0, 32, 5));
    assert_eq!(
        rects(&arrangement),
        [
            ("c", Rect::new(0, 0, 10, 5)),
            ("b", Rect::new(11, 0, 10, 5)),
            ("a", Rect::new(22, 0, 10, 5)),
        ]
    );
}

#[test]
fn docking_beside_splits_a_place_or_joins_a_group() {
    let mut layout = three();
    layout
        .move_panel(
            &"c",
            &Target::Edge {
                of: "b",
                side: Direction::Down,
            },
        )
        .expect("dock");
    let Node::Group(root) = layout.root() else {
        panic!("a row");
    };
    assert_eq!(root.members().len(), 2);
    let Node::Group(split) = root.members()[1].node() else {
        panic!("b split");
    };
    assert_eq!(split.axis(), PanelGroupAxis::Vertical);
    let arrangement = layout.arrange(Rect::new(0, 0, 32, 11));
    assert_eq!(
        rects(&arrangement),
        [
            ("a", Rect::new(0, 0, 10, 11)),
            ("b", Rect::new(11, 0, 21, 5)),
            ("c", Rect::new(11, 6, 21, 5)),
        ]
    );
    // Docking left of `a` joins the row; `b` and `c`'s column survives.
    layout
        .move_panel(
            &"c",
            &Target::Edge {
                of: "a",
                side: Direction::Left,
            },
        )
        .expect("dock");
    assert_eq!(layout.keys(), ["c", "a", "b"]);
    assert!(matches!(layout.root(), Node::Group(group) if group.members().len() == 3));
}

#[test]
fn stacking_builds_tabs_and_unstacking_splits() {
    let mut layout = three();
    layout.move_panel(&"c", &Target::Stack("b")).expect("stack");
    let arrangement = layout.arrange(Rect::new(0, 0, 32, 5));
    assert_eq!(arrangement.panels.len(), 2);
    assert_eq!(arrangement.panels[1].key, "c");
    assert_eq!(arrangement.panels[1].tabs, ["b", "c"]);
    layout.cycle_tab(&"c", true).expect("two tabs");
    assert_eq!(layout.arrange(Rect::new(0, 0, 32, 5)).panels[1].key, "b");
    layout
        .move_panel(
            &"c",
            &Target::Edge {
                of: "b",
                side: Direction::Right,
            },
        )
        .expect("out of the stack");
    assert_eq!(layout.arrange(Rect::new(0, 0, 32, 5)).panels.len(), 3);
    // Closing the shown tab shows the next.
    layout.move_panel(&"a", &Target::Stack("b")).expect("stack");
    layout.close(&"a").expect("close");
    let arrangement = layout.arrange(Rect::new(0, 0, 32, 5));
    assert_eq!(arrangement.panels[0].key, "b");
    assert_eq!(arrangement.panels[0].tabs, ["b"]);
}

#[test]
fn docking_along_the_root() {
    let mut layout = three();
    layout
        .move_panel(&"b", &Target::Root(Direction::Down))
        .expect("dock");
    let arrangement = layout.arrange(Rect::new(0, 0, 32, 9));
    assert_eq!(arrangement.panels[2].key, "b");
    assert_eq!(
        arrangement.panels[2].rect.y,
        arrangement.panels[0].rect.bottom() + 1
    );
}

#[test]
fn directional_focus_and_moves_follow_the_geometry() {
    let mut layout =
        PanelLayout::new(row([panel("a"), column([panel("b"), panel("c")])])).with_options(gap());
    layout.arrange_in(Rect::new(0, 0, 40, 20));
    // `c` is the nearest panel right of `a`'s middle.
    layout
        .command(PanelCommand::Focus(Direction::Right))
        .expect("right of a");
    assert_eq!(layout.focused(), Some(&"c"));
    layout
        .command(PanelCommand::Focus(Direction::Up))
        .expect("b is above c");
    assert_eq!(layout.focused(), Some(&"b"));
    assert_eq!(
        layout.command(PanelCommand::Focus(Direction::Right)),
        Err(PanelRefusal::NoNeighbor)
    );
    layout
        .command(PanelCommand::Move(Direction::Left))
        .expect("swap with a");
    assert_eq!(layout.keys(), ["b", "a", "c"]);
}

#[test]
fn snapshots_restore_and_reconcile_keys() {
    let mut layout = three();
    layout.close(&"a").expect("close");
    layout.move_panel(&"c", &Target::Swap("b")).expect("swap");
    let json = serde_json::to_string(&layout.snapshot()).expect("serialize");
    let snapshot: PanelSnapshot<String> = serde_json::from_str(&json).expect("deserialize");
    let mut restored = PanelLayout::new(row([
        panel("a".to_owned()).size(Size::cells(10)),
        panel("b".to_owned()).fill(),
        panel("c".to_owned()).size(Size::cells(10)),
        panel("d".to_owned()),
    ]));
    restored.restore(snapshot);
    // `d` follows `c`, its neighbour in the default layout.
    assert_eq!(restored.keys(), ["a", "c", "d", "b"]);
    assert!(restored.is_closed(&"a".to_owned()));
}

#[test]
fn saved_stacks_load_with_every_tab() {
    let mut layout = three();
    layout.move_panel(&"c", &Target::Stack("b")).expect("stack");
    layout.activate_tab(&"b");
    let json = serde_json::to_string(&layout.save()).expect("serialize");
    let save: PanelSave<String> = serde_json::from_str(&json).expect("deserialize");
    let mut restored = PanelLayout::new(row([
        panel("a".to_owned()),
        panel("b".to_owned()),
        panel("c".to_owned()),
    ]));
    restored.load(save);
    assert_eq!(restored.stack_of(&"b".to_owned()), ["b", "c"]);
    assert_eq!(restored.keys(), ["a", "b", "c"]);
}

#[test]
fn menu_entries_offer_what_hides_panels() {
    let mut layout = three();
    layout.close(&"a").expect("close");
    layout.set_minimized(&"c", true).expect("minimize");
    assert_eq!(
        layout.menu_entries(),
        [
            LayoutMenuEntry::Reopen("a"),
            LayoutMenuEntry::Restore("c"),
            LayoutMenuEntry::Reset,
        ]
    );
    layout
        .run_menu_entry(&LayoutMenuEntry::Reopen("a"))
        .expect("reopen");
    assert!(layout.is_open(&"a"));
}

#[test]
fn reset_restores_the_default_layout() {
    let mut layout = three();
    layout.move_panel(&"a", &Target::Swap("c")).expect("swap");
    layout.set_minimized(&"b", true).expect("minimize");
    layout.reset();
    assert_eq!(layout.keys(), ["a", "b", "c"]);
    assert!(!layout.is_minimized(&"b"));
}

#[test]
fn removing_and_inserting_panels() {
    let mut layout = three();
    layout.remove(&"b");
    assert_eq!(layout.keys(), ["a", "c"]);
    layout.insert(
        "d",
        PanelSpec::new(),
        Some(Target::Edge {
            of: "a",
            side: Direction::Down,
        }),
    );
    assert_eq!(layout.keys(), ["a", "d", "c"]);
}

#[test]
fn keymap_sequences_run_commands() {
    let keymap = PanelKeymap::default();
    let mut pending = Vec::new();
    let ctrl_w = KeyStroke::with_modifiers(
        KeyCode::Char('w'),
        Modifiers {
            ctrl: true,
            ..Modifiers::NONE
        },
    );
    assert_eq!(keymap.feed(&mut pending, ctrl_w), KeymapOutcome::Pending);
    assert_eq!(
        keymap.feed(&mut pending, KeyStroke::simple(KeyCode::Char('z'))),
        KeymapOutcome::Command(PanelCommand::ToggleMaximize)
    );
    assert_eq!(pending, Vec::new());
    assert_eq!(
        keymap.feed(&mut pending, KeyStroke::simple(KeyCode::Char('x'))),
        KeymapOutcome::Ignored
    );
    let shift_l = KeyStroke::with_modifiers(
        KeyCode::Char('L'),
        Modifiers {
            shift: true,
            ..Modifiers::NONE
        },
    );
    keymap.feed(&mut pending, ctrl_w);
    assert_eq!(
        keymap.feed(&mut pending, shift_l),
        KeymapOutcome::Command(PanelCommand::Move(Direction::Right))
    );
}

// --- Component ------------------------------------------------------------------------------

struct Harness {
    layout: RefCell<PanelLayout<&'static str>>,
    area: Rect,
    content: fn(&'static str) -> PanelContent<'static>,
    chrome: PanelChrome,
}

fn plain(key: &'static str) -> PanelContent<'static> {
    PanelContent::new(key, TextBlock::new(format!("{key} body")))
}

impl Harness {
    fn new(layout: PanelLayout<&'static str>, width: u16, height: u16) -> Self {
        Self {
            layout: RefCell::new(layout),
            area: Rect::new(0, 0, width, height),
            content: plain,
            chrome: PanelChrome::default(),
        }
    }

    fn component(&self) -> PanelLayoutComponent<'_, &'static str> {
        PanelLayoutComponent::new("work", &self.layout)
            .chrome(self.chrome)
            .contents(|key| (self.content)(key))
    }

    fn layout_node(&self, component: &PanelLayoutComponent<'_, &'static str>) -> LayoutNode {
        component.layout(
            Constraints::tight(CellSize::new(self.area.width, self.area.height)),
            &mut LayoutCx::new(),
        )
    }

    fn render(&self) -> (Vec<String>, Vec<String>) {
        let component = self.component();
        let node = self.layout_node(&component);
        let mut buffer = Buffer::empty(self.area);
        let mut frame = Frame::new(&mut buffer);
        {
            let mut cx = PaintCx::new(&mut frame);
            component.paint(&node, &mut cx);
        }
        let hits = frame
            .hits()
            .regions()
            .iter()
            .map(|region| region.id.as_str().to_owned())
            .collect();
        let rows = (0..self.area.height)
            .map(|y| {
                (0..self.area.width)
                    .map(|x| {
                        buffer
                            .get(Point::new(x, y))
                            .map_or_else(|| " ".to_owned(), |cell| cell.symbol.to_string())
                    })
                    .collect::<String>()
            })
            .collect();
        (rows, hits)
    }

    fn send(&self, event: &Event) -> bmux_tui::event::EventOutcome {
        let component = self.component();
        let node = self.layout_node(&component);
        let mut cx = EventCx::new(&node);
        component.event(event, &node, &mut cx)
    }

    fn mouse(&self, kind: MouseEventKind, x: u16, y: u16) -> bmux_tui::event::EventOutcome {
        self.send(&Event::Mouse(MouseEvent::new(kind, Point::new(x, y))))
    }

    fn key(&self, stroke: KeyStroke) -> bmux_tui::event::EventOutcome {
        self.send(&Event::Key(stroke))
    }
}

fn ctrl_w() -> KeyStroke {
    KeyStroke::with_modifiers(
        KeyCode::Char('w'),
        Modifiers {
            ctrl: true,
            ..Modifiers::NONE
        },
    )
}

fn two() -> PanelLayout<&'static str> {
    PanelLayout::new(row([
        panel("left").size(Size::cells(20)),
        panel("right").fill(),
    ]))
}

#[test]
fn panes_draw_titles_and_controls_on_the_focused_panel() {
    let harness = Harness::new(two(), 50, 6);
    let (rows, hits) = harness.render();
    assert!(rows[0].starts_with("┌left"), "{rows:?}");
    assert!(rows[0].contains("┤ ▾ ⤢ × ├"), "{rows:?}");
    assert!(rows[1].contains("left body"));
    assert!(rows[1].contains("right body"));
    // Only the focused panel shows its controls.
    assert_eq!(rows[0].matches('×').count(), 1, "{rows:?}");
    assert!(hits.iter().any(|id| id == "work.divider.0"), "{hits:?}");
    assert!(
        hits.iter().any(|id| id == "work.left.action.close"),
        "{hits:?}"
    );
    assert!(hits.iter().any(|id| id == "work.right.title"), "{hits:?}");
}

#[test]
fn clicking_controls_minimizes_maximizes_and_closes() {
    let harness = Harness::new(two(), 50, 6);
    let (rows, _) = harness.render();
    let close = u16::try_from(rows[0].chars().position(|ch| ch == '×').expect("close")).expect("x");
    harness.mouse(MouseEventKind::Down(MouseButton::Left), close, 0);
    assert!(harness.layout.borrow().is_closed(&"left"));
    harness.layout.borrow_mut().reopen(&"left").expect("closed");
    harness.layout.borrow_mut().focus(&"left").expect("open");
    let (rows, _) = harness.render();
    let minimize =
        u16::try_from(rows[0].chars().position(|ch| ch == '▾').expect("minimize")).expect("x");
    harness.mouse(MouseEventKind::Down(MouseButton::Left), minimize, 0);
    assert!(harness.layout.borrow().is_minimized(&"left"));
    // A click anywhere on the strip restores it.
    harness.mouse(MouseEventKind::Down(MouseButton::Left), 1, 3);
    assert!(!harness.layout.borrow().is_minimized(&"left"));
}

#[test]
fn double_clicking_a_title_maximizes() {
    let harness = Harness::new(two(), 50, 6);
    harness.mouse(MouseEventKind::Down(MouseButton::Left), 30, 0);
    harness.mouse(MouseEventKind::Up(MouseButton::Left), 30, 0);
    assert_eq!(harness.layout.borrow().focused(), Some(&"right"));
    harness.mouse(MouseEventKind::Down(MouseButton::Left), 30, 0);
    assert_eq!(harness.layout.borrow().maximized(), Some(&"right"));
}

#[test]
fn dragging_a_divider_resizes() {
    let harness = Harness::new(two(), 50, 6);
    // Overlay dividers cover the left pane's right border, column 19.
    harness.mouse(MouseEventKind::Down(MouseButton::Left), 19, 2);
    harness.mouse(MouseEventKind::Drag(MouseButton::Left), 24, 2);
    harness.mouse(MouseEventKind::Up(MouseButton::Left), 24, 2);
    let arrangement = harness.layout.borrow().arrange(Rect::new(0, 0, 50, 6));
    assert_eq!(arrangement.panels[0].rect.width, 25);
    assert!(harness.layout.borrow().has_layout_changes());
}

#[test]
fn dragging_a_title_docks_the_panel() {
    let harness = Harness::new(
        PanelLayout::new(row([panel("a"), panel("b"), panel("c")])),
        60,
        12,
    );
    // Drag `a`'s title onto the lower part of `c`.
    harness.mouse(MouseEventKind::Down(MouseButton::Left), 5, 0);
    harness.mouse(MouseEventKind::Drag(MouseButton::Left), 10, 2);
    assert_eq!(harness.layout.borrow().dragging(), Some(&"a"));
    harness.mouse(MouseEventKind::Drag(MouseButton::Left), 50, 10);
    let preview = harness
        .layout
        .borrow()
        .drop_preview()
        .expect("a drop target");
    assert!(preview.contains(Point::new(50, 10)), "{preview:?}");
    let (_, _) = harness.render();
    harness.mouse(MouseEventKind::Up(MouseButton::Left), 50, 10);
    assert_eq!(harness.layout.borrow().drop_preview(), None);
    assert_eq!(harness.layout.borrow().dragging(), None);
    let arrangement = harness.layout.borrow().arrange(Rect::new(0, 0, 60, 12));
    let a = arrangement.panel(&"a").expect("shown").rect;
    let c = arrangement.panel(&"c").expect("shown").rect;
    assert_eq!(a.x, c.x);
    assert!(a.y > c.y, "{a:?} below {c:?}");
}

#[test]
fn dropping_on_a_title_stacks_and_tabs_switch() {
    let harness = Harness::new(PanelLayout::new(row([panel("a"), panel("b")])), 60, 8);
    harness.mouse(MouseEventKind::Down(MouseButton::Left), 5, 0);
    harness.mouse(MouseEventKind::Drag(MouseButton::Left), 40, 0);
    harness.mouse(MouseEventKind::Up(MouseButton::Left), 40, 0);
    let (rows, _) = harness.render();
    assert!(rows[0].contains(" b │ a "), "{rows:?}");
    // Click the `b` tab.
    let tab = rows[0].find(" b ").expect("tab");
    let b = u16::try_from(rows[0][..tab].chars().count()).expect("x") + 1;
    harness.mouse(MouseEventKind::Down(MouseButton::Left), b, 0);
    harness.mouse(MouseEventKind::Up(MouseButton::Left), b, 0);
    let arrangement = harness.layout.borrow().arrange(Rect::new(0, 0, 60, 8));
    assert_eq!(arrangement.panels[0].key, "b");
}

#[test]
fn keys_run_panel_commands_before_the_focused_body() {
    let harness = Harness::new(two(), 50, 6);
    harness.key(ctrl_w());
    harness.key(KeyStroke::simple(KeyCode::Char('l')));
    assert_eq!(harness.layout.borrow().focused(), Some(&"right"));
    harness.key(ctrl_w());
    harness.key(KeyStroke::simple(KeyCode::Char('z')));
    assert_eq!(harness.layout.borrow().maximized(), Some(&"right"));
    harness.key(KeyStroke::simple(KeyCode::Escape));
    assert_eq!(harness.layout.borrow().maximized(), None);
}

#[test]
fn bare_panels_fill_their_place_and_title_content_replaces_the_title() {
    let mut harness = Harness::new(two(), 50, 6);
    harness.content = |key| match key {
        "left" => PanelContent::bare(TextBlock::new("left bare")),
        _ => PanelContent::new(key, TextBlock::new("right body"))
            .title_content(TextBlock::new("custom title")),
    };
    let (rows, hits) = harness.render();
    assert!(rows[0].starts_with("left bare"), "{rows:?}");
    assert!(rows[0].contains("custom title"), "{rows:?}");
    assert!(!rows[0].contains("right"), "{rows:?}");
    assert!(
        !hits.iter().any(|id| id.starts_with("work.left.")),
        "{hits:?}"
    );
    // A press on a bare panel's first row reaches its body, not window chrome.
    harness.layout.borrow_mut().focus(&"right").expect("open");
    harness.mouse(MouseEventKind::Down(MouseButton::Left), 2, 0);
    assert_eq!(harness.layout.borrow().focused(), Some(&"left"));
    assert_eq!(harness.layout.borrow().dragging(), None);
    // Minimized, it still draws only its body: no strip chrome or restore control.
    harness
        .layout
        .borrow_mut()
        .set_minimized(&"left", true)
        .expect("minimizable");
    let (rows, hits) = harness.render();
    assert!(rows[0].starts_with("lef"), "{rows:?}");
    assert!(
        !hits.iter().any(|id| id.starts_with("work.left.")),
        "{hits:?}"
    );
}

thread_local! {
    static TITLE_PRESSES: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

/// A title that counts the presses it receives.
struct PressedTitle(TextBlock);

impl Component for PressedTitle {
    fn revision(&self) -> bmux_tui::component::ComponentRevision {
        self.0.revision()
    }

    fn layout(&self, constraints: Constraints, cx: &mut LayoutCx) -> LayoutNode {
        self.0.layout(constraints, cx)
    }

    fn paint(&self, layout: &LayoutNode, cx: &mut PaintCx<'_, '_>) {
        self.0.paint(layout, cx);
    }

    fn event(
        &self,
        event: &Event,
        _: &LayoutNode,
        _: &mut EventCx<'_>,
    ) -> bmux_tui::event::EventOutcome {
        if matches!(
            event,
            Event::Mouse(MouseEvent {
                kind: MouseEventKind::Down(_),
                ..
            })
        ) {
            TITLE_PRESSES.with(|presses| presses.set(presses.get() + 1));
            bmux_tui::event::EventOutcome::Redraw
        } else {
            bmux_tui::event::EventOutcome::Ignored
        }
    }
}

#[test]
fn title_content_receives_presses_even_on_a_minimized_row() {
    let mut harness = Harness::new(
        PanelLayout::new(column([panel("top"), panel("bottom")])),
        40,
        10,
    );
    harness.content = |key| {
        PanelContent::new(key, TextBlock::new("body"))
            .title_content(PressedTitle(TextBlock::new(format!("{key} tabs"))))
    };
    let (rows, _) = harness.render();
    assert!(rows[0].contains("top tabs"), "{rows:?}");
    harness.mouse(MouseEventKind::Down(MouseButton::Left), 3, 0);
    harness.mouse(MouseEventKind::Up(MouseButton::Left), 3, 0);
    assert_eq!(TITLE_PRESSES.with(std::cell::Cell::get), 1);
    harness
        .layout
        .borrow_mut()
        .set_minimized(&"bottom", true)
        .expect("minimizable");
    let (rows, _) = harness.render();
    let row = rows
        .iter()
        .position(|row| row.contains("bottom tabs"))
        .expect("a title row");
    harness.mouse(
        MouseEventKind::Down(MouseButton::Left),
        3,
        u16::try_from(row).expect("short"),
    );
    assert_eq!(TITLE_PRESSES.with(std::cell::Cell::get), 2);
    assert!(!harness.layout.borrow().is_minimized(&"bottom"));
}

#[test]
fn chrome_sets_borders_and_the_tab_separator() {
    let mut harness = Harness::new(PanelLayout::new(row([stack(["one", "two"]).fill()])), 40, 5);
    harness.chrome = PanelChrome {
        borders: crate::theme::ComponentChrome {
            border_set: Some(bmux_tui::chrome::BorderSet::DOUBLE),
            focus_gradient: None,
        },
        tab_separator: " · ",
        ..PanelChrome::default()
    };
    let (rows, _) = harness.render();
    assert!(rows[0].starts_with("╔ one  ·  two "), "{rows:?}");
    // The second tab starts after the wider separator.
    let column =
        u16::try_from(rows[0].chars().position(|c| c == 't').expect("tab")).expect("narrow");
    harness.mouse(MouseEventKind::Down(MouseButton::Left), column, 0);
    harness.mouse(MouseEventKind::Up(MouseButton::Left), column, 0);
    let (rows, _) = harness.render();
    assert!(rows[1].contains("two body"), "{rows:?}");
}

#[test]
fn layout_only_features_ignore_the_pointer_controls() {
    let harness = Harness::new(two(), 50, 6);
    let component = PanelLayoutComponent::new("work", &harness.layout)
        .features(PanelFeatures::layout_only())
        .contents(|key| PanelContent::new(*key, TextBlock::new(*key)));
    let node = component.layout(
        Constraints::tight(CellSize::new(50, 6)),
        &mut LayoutCx::new(),
    );
    let mut buffer = Buffer::empty(Rect::new(0, 0, 50, 6));
    let mut frame = Frame::new(&mut buffer);
    {
        let mut cx = PaintCx::new(&mut frame);
        component.paint(&node, &mut cx);
    }
    assert!(
        frame
            .hits()
            .regions()
            .iter()
            .all(|region| !region.id.as_str().contains("divider")
                && !region.id.as_str().contains(".title")
                && !region.id.as_str().contains(".action."))
    );
}

// --- Properties -----------------------------------------------------------------------------

mod properties {
    use proptest::prelude::*;

    use super::super::tree::{Node, keys};
    use super::*;

    const KEYS: [&str; 6] = ["a", "b", "c", "d", "e", "f"];

    #[derive(Debug, Clone)]
    enum Op {
        Close(usize),
        Reopen(usize),
        Minimize(usize, bool),
        Maximize(usize),
        Present(usize, bool),
        Move(usize, usize, u8),
        Resize(usize, i8),
        Divider(usize, i8),
        Focus(u8),
        Reset,
    }

    fn op() -> impl Strategy<Value = Op> {
        let key = 0..KEYS.len();
        prop_oneof![
            key.clone().prop_map(Op::Close),
            key.clone().prop_map(Op::Reopen),
            (key.clone(), any::<bool>()).prop_map(|(k, on)| Op::Minimize(k, on)),
            key.clone().prop_map(Op::Maximize),
            (key.clone(), any::<bool>()).prop_map(|(k, on)| Op::Present(k, on)),
            (key.clone(), key.clone(), 0u8..7).prop_map(|(a, b, how)| Op::Move(a, b, how)),
            (key, any::<i8>()).prop_map(|(k, d)| Op::Resize(k, d)),
            (0usize..8, any::<i8>()).prop_map(|(i, d)| Op::Divider(i, d)),
            (0u8..4).prop_map(Op::Focus),
            Just(Op::Reset),
        ]
    }

    fn check_tree(node: &Node<&'static str>, parent_axis: Option<PanelGroupAxis>, root: bool) {
        match node {
            Node::Panel(_) => {}
            Node::Stack(stack) => {
                assert!(stack.tabs().len() >= 2, "a stack of {}", stack.tabs().len());
                assert!(stack.active() < stack.tabs().len());
            }
            Node::Group(group) => {
                assert!(
                    group.members().len() >= 2 || root,
                    "a group of {}",
                    group.members().len()
                );
                assert_ne!(Some(group.axis()), parent_axis, "nested same-axis group");
                for member in group.members() {
                    check_tree(member.node(), Some(group.axis()), false);
                }
            }
        }
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(256))]

        #[test]
        fn operations_keep_the_tree_whole(ops in proptest::collection::vec(op(), 1..40)) {
            let mut layout = PanelLayout::new(row([
                panel("a").size(Size::cells(12)),
                column([panel("b"), stack(["c", "d"])]).fill(),
                column([panel("e"), panel("f").size(Size::percent(30))]),
            ]));
            let area = Rect::new(0, 0, 90, 30);
            for op in ops {
                layout.arrange_in(area);
                let _ = match op {
                    Op::Close(k) => layout.close(&KEYS[k]),
                    Op::Reopen(k) => layout.reopen(&KEYS[k]),
                    Op::Minimize(k, on) => layout.set_minimized(&KEYS[k], on),
                    Op::Maximize(k) => layout.toggle_maximize(&KEYS[k]).map(|_| ()),
                    Op::Present(k, on) => {
                        layout.set_present(&KEYS[k], on);
                        Ok(())
                    }
                    Op::Move(a, b, how) => {
                        let of = KEYS[b];
                        let target = match how {
                            0 => Target::Swap(of),
                            1 => Target::Stack(of),
                            2 => Target::Edge { of, side: Direction::Left },
                            3 => Target::Edge { of, side: Direction::Down },
                            4 => Target::Edge { of, side: Direction::Right },
                            5 => Target::Root(Direction::Up),
                            _ => Target::Root(Direction::Right),
                        };
                        layout.move_panel(&KEYS[a], &target)
                    }
                    Op::Resize(k, d) => layout.resize(&KEYS[k], None, i32::from(d)),
                    Op::Divider(i, d) => layout.resize_divider(i, i32::from(d)),
                    Op::Focus(direction) => layout.focus_direction(match direction {
                        0 => Direction::Left,
                        1 => Direction::Right,
                        2 => Direction::Up,
                        _ => Direction::Down,
                    }),
                    Op::Reset => {
                        layout.reset();
                        Ok(())
                    }
                };
                // Every panel is in the tree exactly once.
                let mut found = Vec::new();
                keys(layout.root(), &mut found);
                found.sort_unstable();
                prop_assert_eq!(found, KEYS.to_vec());
                check_tree(layout.root(), None, true);
                // Shown panels lie inside the area without overlapping.
                let arrangement = layout.arrange(area);
                for (index, placed) in arrangement.panels.iter().enumerate() {
                    prop_assert!(placed.rect.right() <= area.right());
                    prop_assert!(placed.rect.bottom() <= area.bottom());
                    prop_assert!(layout.is_open(&placed.key));
                    for other in &arrangement.panels[index + 1..] {
                        prop_assert!(
                            placed.rect.intersection(other.rect).is_empty(),
                            "{:?} overlaps {:?}",
                            placed,
                            other
                        );
                    }
                }
                // Focus is on an open panel whenever one is open.
                if KEYS.iter().any(|key| layout.is_open(key)) {
                    prop_assert!(layout.focused().is_some_and(|key| layout.is_open(key)));
                }
            }
        }
    }
}

#[test]
fn dragging_a_tab_into_its_own_stack_splits_it_out() {
    let harness = Harness::new(
        PanelLayout::new(row([stack(["one", "two"]).fill()])),
        40,
        10,
    );
    let (rows, _) = harness.render();
    let column =
        u16::try_from(rows[0].chars().position(|c| c == 't').expect("tab")).expect("narrow");
    // Drag the `two` tab down into the stack's own lower half.
    harness.mouse(MouseEventKind::Down(MouseButton::Left), column, 0);
    harness.mouse(MouseEventKind::Drag(MouseButton::Left), column, 3);
    harness.mouse(MouseEventKind::Drag(MouseButton::Left), 20, 8);
    let preview = harness
        .layout
        .borrow()
        .drop_preview()
        .expect("a drop target");
    assert!(preview.contains(Point::new(20, 8)), "{preview:?}");
    harness.mouse(MouseEventKind::Up(MouseButton::Left), 20, 8);
    let arrangement = harness.layout.borrow().arrange(Rect::new(0, 0, 40, 10));
    let one = arrangement.panel(&"one").expect("shown");
    let two = arrangement.panel(&"two").expect("shown");
    assert!(one.tabs.len() < 2 && two.tabs.len() < 2, "{arrangement:?}");
    assert!(two.rect.y > one.rect.y, "{two:?} below {one:?}");
}

#[test]
fn dropping_a_tab_on_an_earlier_tab_takes_its_place() {
    let mut layout = PanelLayout::new(row([stack(["a", "b", "c"]).fill()]));
    layout
        .move_panel(&"c", &Target::Stack("a"))
        .expect("reorder");
    let arrangement = layout.arrange(Rect::new(0, 0, 40, 5));
    assert_eq!(arrangement.panels[0].tabs, ["c", "a", "b"]);
    assert_eq!(arrangement.panels[0].key, "c");
    layout
        .move_panel(&"c", &Target::Stack("b"))
        .expect("reorder");
    assert_eq!(
        layout.arrange(Rect::new(0, 0, 40, 5)).panels[0].tabs,
        ["a", "b", "c"]
    );
}

fn review() -> PanelLayout<&'static str> {
    PanelLayout::new(row([
        panel("files").size(Size::cells(20)),
        panel("doc").fill(),
        panel("threads").size(Size::cells(30)),
    ]))
    .with_options(gap())
    .relocate_below(
        &"threads",
        100,
        Target::Edge {
            of: "doc",
            side: Direction::Down,
        },
    )
}

fn with_spot_size(layout: PanelLayout<&'static str>, size: Size) -> PanelLayout<&'static str> {
    let mut layout = layout;
    let relocation = layout.relocation(&"threads").cloned().expect("rule");
    layout.set_relocation(&"threads", Some(relocation.size(size)));
    layout
}

const WIDE: Rect = Rect::new(0, 0, 120, 30);
const NARROW: Rect = Rect::new(0, 0, 80, 30);

#[test]
fn relocation_moves_a_panel_while_narrow_and_back() {
    let mut layout = with_spot_size(review(), Size::cells(8));
    let wide = layout.arrange_in(WIDE).clone();
    assert_eq!(
        rects(&wide),
        [
            ("files", Rect::new(0, 0, 20, 30)),
            ("doc", Rect::new(21, 0, 68, 30)),
            ("threads", Rect::new(90, 0, 30, 30)),
        ]
    );
    assert_eq!(wide.relocated, [] as [&str; 0]);
    let narrow = layout.arrange_in(NARROW).clone();
    assert_eq!(
        rects(&narrow),
        [
            ("files", Rect::new(0, 0, 20, 30)),
            ("doc", Rect::new(21, 0, 59, 21)),
            ("threads", Rect::new(21, 22, 59, 8)),
        ]
    );
    assert_eq!(narrow.relocated, ["threads"]);
    // The user's tree is unchanged, and so is what is saved.
    assert_eq!(layout.keys(), ["files", "doc", "threads"]);
    assert_eq!(layout.snapshot().root, review().snapshot().root);
    assert_eq!(rects(&layout.arrange_in(WIDE).clone()), rects(&wide));
}

#[test]
fn relocated_panels_remember_their_own_size_there() {
    let mut layout = with_spot_size(review(), Size::cells(8));
    let narrow = layout.arrange_in(NARROW).clone();
    let divider = narrow
        .dividers
        .iter()
        .position(|divider| divider.axis == PanelGroupAxis::Vertical)
        .expect("divider under the document");
    layout.resize_divider(divider, -2).expect("resize");
    assert_eq!(
        layout
            .arrange_in(NARROW)
            .panel(&"threads")
            .expect("shown")
            .rect,
        Rect::new(21, 20, 59, 10)
    );
    // Its width on the right is its own.
    assert_eq!(
        layout
            .arrange_in(WIDE)
            .panel(&"threads")
            .expect("shown")
            .rect,
        Rect::new(90, 0, 30, 30)
    );
    assert_eq!(
        layout
            .arrange_in(NARROW)
            .panel(&"threads")
            .expect("shown")
            .rect,
        Rect::new(21, 20, 59, 10)
    );
    // Resizing on the right does not change its height below.
    layout.arrange_in(WIDE);
    layout.resize(&"threads", None, 4).expect("grow");
    assert_eq!(
        layout
            .arrange_in(WIDE)
            .panel(&"threads")
            .expect("shown")
            .rect,
        Rect::new(86, 0, 34, 30)
    );
    assert_eq!(
        layout
            .arrange_in(NARROW)
            .panel(&"threads")
            .expect("shown")
            .rect,
        Rect::new(21, 20, 59, 10)
    );
    // `set_size` and `reset_size` act on the spot it is in.
    layout.set_size(&"threads", Size::cells(5)).expect("set");
    assert_eq!(
        layout
            .arrange_in(NARROW)
            .panel(&"threads")
            .expect("shown")
            .rect,
        Rect::new(21, 25, 59, 5)
    );
    layout.reset_size(&"threads").expect("reset");
    assert_eq!(
        layout
            .arrange_in(NARROW)
            .panel(&"threads")
            .expect("shown")
            .rect,
        Rect::new(21, 22, 59, 8)
    );
    assert_eq!(
        layout
            .arrange_in(WIDE)
            .panel(&"threads")
            .expect("shown")
            .rect,
        Rect::new(86, 0, 34, 30)
    );
}

#[test]
fn resizing_beside_a_relocated_panel_reaches_the_users_tree() {
    let mut layout = with_spot_size(review(), Size::cells(8));
    let narrow = layout.arrange_in(NARROW).clone();
    let divider = narrow
        .dividers
        .iter()
        .position(|divider| divider.axis == PanelGroupAxis::Horizontal)
        .expect("divider after files");
    layout.resize_divider(divider, 5).expect("resize");
    assert_eq!(
        layout
            .arrange_in(NARROW)
            .panel(&"files")
            .expect("shown")
            .rect,
        Rect::new(0, 0, 25, 30)
    );
    // The files panel is wider in the user's tree too.
    assert_eq!(
        layout.arrange_in(WIDE).panel(&"files").expect("shown").rect,
        Rect::new(0, 0, 25, 30)
    );
    assert_eq!(
        layout
            .arrange_in(WIDE)
            .panel(&"threads")
            .expect("shown")
            .rect,
        Rect::new(90, 0, 30, 30)
    );
}

#[test]
fn relocated_spot_sizes_survive_snapshots_and_old_snapshots_load() {
    let mut layout = with_spot_size(review(), Size::cells(8));
    layout.arrange_in(NARROW);
    layout.set_size(&"threads", Size::cells(12)).expect("set");
    let json: &'static str =
        String::leak(serde_json::to_string(&layout.save()).expect("serialize"));
    let snapshot: PanelSave<&str> = serde_json::from_str(json).expect("deserialize");
    assert_eq!(snapshot.spot_sizes, [("threads", Size::cells(12))]);
    let mut restored = with_spot_size(review(), Size::cells(8));
    restored.load(snapshot);
    assert_eq!(
        restored
            .arrange_in(NARROW)
            .panel(&"threads")
            .expect("shown")
            .rect,
        Rect::new(21, 18, 59, 12)
    );
    // A snapshot saved before relocations, kept panels and grown groups existed.
    let mut value: serde_json::Value = serde_json::from_str(json).expect("value");
    let object = value.as_object_mut().expect("object");
    object.remove("spot_sizes");
    object.remove("kept_shown");
    object.remove("relocation_suspended");
    let group = object["root"]["Group"].as_object_mut().expect("group");
    group.remove("grow_focused");
    group.remove("user_sized");
    let old_json: &'static str = String::leak(value.to_string());
    let old: PanelSave<&str> = serde_json::from_str(old_json).expect("old snapshots load");
    assert_eq!(old.spot_sizes, []);
    assert_eq!(old.kept_shown, [] as [&str; 0]);
    let mut restored = with_spot_size(review(), Size::cells(8));
    restored.load(old);
    assert_eq!(
        restored
            .arrange_in(NARROW)
            .panel(&"threads")
            .expect("shown")
            .rect,
        Rect::new(21, 22, 59, 8)
    );
}

#[test]
fn moving_a_relocated_panel_suspends_its_rule_until_wide_again() {
    let mut layout = review();
    layout.arrange_in(NARROW);
    layout
        .move_panel(&"threads", &Target::Root(Direction::Left))
        .expect("move");
    let narrow = layout.arrange_in(NARROW).clone();
    assert_eq!(narrow.relocated, [] as [&str; 0], "the user's move wins");
    assert_eq!(narrow.panels[0].key, "threads");
    assert_eq!(layout.save().relocation_suspended, ["threads"]);
    // Wide again: the rule resumes, from where the user put the panel.
    layout.arrange_in(WIDE);
    assert_eq!(layout.save().relocation_suspended, [] as [&str; 0]);
    let narrow = layout.arrange_in(NARROW).clone();
    assert_eq!(narrow.relocated, ["threads"]);
    let doc = narrow.panel(&"doc").expect("shown").rect;
    let threads = narrow.panel(&"threads").expect("shown").rect;
    assert_eq!(threads.y, doc.bottom() + 1);
    assert_eq!(layout.arrange_in(WIDE).panels[0].key, "threads");
}

#[test]
fn auto_hidden_panels_show_when_the_user_asks() {
    let mut layout = review().with_spec(
        &"files",
        PanelSpec::new().auto_hide_below(100).hide_below(60),
    );
    assert!(layout.arrange(WIDE).shows(&"files"));
    assert!(!layout.arrange(NARROW).shows(&"files"));
    assert_eq!(layout.arrange(NARROW).pushed_out, ["files"]);
    layout.reveal(&"files").expect("show");
    assert!(layout.is_kept_shown(&"files"));
    assert!(layout.arrange(NARROW).shows(&"files"));
    assert!(!layout.arrange(Rect::new(0, 0, 50, 30)).shows(&"files"));
    let saved = layout.save();
    assert_eq!(saved.kept_shown, ["files"]);
    layout.close(&"files").expect("close");
    assert!(!layout.is_kept_shown(&"files"));
    layout.reopen(&"files").expect("reopen");
    assert!(layout.arrange(NARROW).shows(&"files"));
    layout.close(&"files").expect("close");
    layout.load(saved);
    assert!(layout.arrange(NARROW).shows(&"files"));
}

#[test]
fn a_tiny_area_shows_the_primary_panel_alone_and_bare() {
    let mut layout = review()
        .with_spec(&"doc", PanelSpec::new().primary(true))
        .with_options(PanelLayoutOptions {
            focus_only_below_height: Some(10),
            bare_when_alone: true,
            ..gap()
        });
    layout.focus(&"files").expect("focus");
    let tiny = layout.arrange(Rect::new(0, 0, 120, 8));
    assert_eq!(rects(&tiny), [("doc", Rect::new(0, 0, 120, 8))]);
    assert!(tiny.focus_only && tiny.bare);
    let full = layout.arrange(WIDE);
    assert_eq!(full.panels.len(), 3);
    assert!(!full.focus_only && !full.bare);
}

#[test]
fn accordion_mode_follows_focus_without_saving() {
    let mut layout =
        PanelLayout::new(column([panel("a"), panel("b"), panel("c")])).with_options(gap());
    let area = Rect::new(0, 0, 20, 20);
    layout.focus(&"b").expect("focus");
    layout.set_mode(PanelMode::Accordion { hide: false });
    let shapes = |layout: &PanelLayout<&'static str>| {
        layout
            .arrange(area)
            .panels
            .iter()
            .map(|panel| (panel.key, panel.shape))
            .collect::<Vec<_>>()
    };
    assert_eq!(
        shapes(&layout),
        [
            ("a", PanelShape::Row),
            ("b", PanelShape::Normal),
            ("c", PanelShape::Row)
        ]
    );
    layout.focus(&"c").expect("focus");
    assert_eq!(
        shapes(&layout),
        [
            ("a", PanelShape::Row),
            ("b", PanelShape::Row),
            ("c", PanelShape::Normal)
        ]
    );
    assert_eq!(layout.snapshot().minimized, [] as [&str; 0]);
    assert!(!layout.is_minimized(&"a"));
    layout.set_mode(PanelMode::Accordion { hide: true });
    assert_eq!(
        rects(&layout.arrange(area)),
        [("c", Rect::new(0, 0, 20, 20))]
    );
    layout.set_mode(PanelMode::Normal);
    assert_eq!(layout.arrange(area).panels.len(), 3);
}

#[test]
fn zoom_mode_maximizes_the_focused_panel_without_saving() {
    let mut layout = three();
    layout.focus(&"b").expect("focus");
    layout.set_mode(PanelMode::Zoom);
    let area = Rect::new(0, 0, 32, 5);
    let zoomed = layout.arrange(area);
    assert_eq!(rects(&zoomed), [("b", area)]);
    assert_eq!(zoomed.maximized, Some("b"));
    assert_eq!(layout.maximized(), None);
    assert_eq!(layout.snapshot().maximized, None);
    layout.focus(&"c").expect("focus");
    assert_eq!(rects(&layout.arrange(area)), [("c", area)]);
    // Restoring leaves the mode.
    layout
        .command(PanelCommand::RestoreMaximized)
        .expect("leave zoom");
    assert_eq!(layout.mode(), PanelMode::Normal);
    assert_eq!(layout.arrange(area).panels.len(), 3);
}

#[test]
fn grow_focused_stops_after_a_manual_resize() {
    let mut layout = PanelLayout::new(row([panel("a"), panel("b"), panel("c")]).grow_focused(3))
        .with_options(gap());
    let area = Rect::new(0, 0, 52, 5);
    let widths = |layout: &mut PanelLayout<&'static str>| {
        layout
            .arrange_in(area)
            .panels
            .iter()
            .map(|panel| panel.rect.width)
            .collect::<Vec<_>>()
    };
    assert_eq!(widths(&mut layout), [30, 10, 10]);
    layout.focus(&"b").expect("focus");
    assert_eq!(widths(&mut layout), [10, 30, 10]);
    layout.resize_divider(0, 2).expect("resize");
    assert_eq!(widths(&mut layout), [12, 28, 10]);
    layout.focus(&"c").expect("focus");
    assert_eq!(widths(&mut layout), [12, 28, 10], "the user's sizes stay");
    let json: &'static str =
        String::leak(serde_json::to_string(&layout.snapshot()).expect("serialize"));
    let snapshot: PanelSnapshot<&str> = serde_json::from_str(json).expect("deserialize");
    let mut restored = PanelLayout::new(row([panel("a"), panel("b"), panel("c")]).grow_focused(3))
        .with_options(gap());
    restored.restore(snapshot);
    assert_eq!(widths(&mut restored), [12, 28, 10]);
    layout.reset_size(&"a").expect("reset");
    assert_eq!(widths(&mut layout), [10, 10, 30]);
}

#[test]
fn dragging_a_relocated_panel_does_not_snap_back() {
    let harness = Harness::new(with_spot_size(review(), Size::cells(8)), 80, 30);
    let _ = harness.render();
    let threads = harness
        .layout
        .borrow()
        .arrangement()
        .and_then(|arrangement| arrangement.panel(&"threads").map(|panel| panel.rect))
        .expect("shown under the document");
    assert_eq!(threads.y, 22);
    harness.mouse(MouseEventKind::Down(MouseButton::Left), 40, 22);
    harness.mouse(MouseEventKind::Drag(MouseButton::Left), 40, 23);
    assert_eq!(harness.layout.borrow().dragging(), Some(&"threads"));
    harness.mouse(MouseEventKind::Drag(MouseButton::Left), 0, 15);
    harness.mouse(MouseEventKind::Up(MouseButton::Left), 0, 15);
    let _ = harness.render();
    let arrangement = harness.layout.borrow().arrangement().expect("arranged");
    assert_eq!(arrangement.relocated, [] as [&str; 0]);
    assert_eq!(arrangement.panels[0].key, "threads");
    assert_eq!(arrangement.panels[0].rect.x, 0);
}

#[test]
fn clicking_a_panel_an_accordion_collapsed_focuses_it() {
    let mut layout = PanelLayout::new(column([panel("a"), panel("b"), panel("c")]));
    layout.focus(&"b").expect("focus");
    layout.set_mode(PanelMode::Accordion { hide: false });
    let harness = Harness::new(layout, 20, 20);
    let _ = harness.render();
    harness.mouse(MouseEventKind::Down(MouseButton::Left), 5, 0);
    // Focusing on release leaves the layout still under the pointer, for a drag.
    assert_eq!(harness.layout.borrow().focused(), Some(&"b"));
    harness.mouse(MouseEventKind::Up(MouseButton::Left), 5, 0);
    assert_eq!(harness.layout.borrow().focused(), Some(&"a"));
    assert!(!harness.layout.borrow().is_minimized(&"b"));
    let arrangement = harness.layout.borrow().arrange(Rect::new(0, 0, 20, 20));
    assert_eq!(arrangement.panels[0].shape, PanelShape::Normal);
    assert_eq!(arrangement.panels[1].shape, PanelShape::Row);
}

#[test]
fn a_panel_alone_and_bare_draws_only_its_body() {
    let layout = review()
        .with_spec(&"doc", PanelSpec::new().primary(true))
        .with_options(PanelLayoutOptions {
            focus_only_below_height: Some(10),
            bare_when_alone: true,
            ..PanelLayoutOptions::default()
        });
    let harness = Harness::new(layout, 60, 6);
    let (rows, hits) = harness.render();
    assert!(rows[0].starts_with("doc body"), "{rows:?}");
    assert!(
        !hits.iter().any(|id| id.starts_with("work.doc.")),
        "{hits:?}"
    );
}

#[test]
fn a_collapsed_title_in_accordion_mode_can_be_dragged() {
    let mut layout = PanelLayout::new(row([
        column([panel("a"), panel("b"), panel("c")]),
        panel("d"),
    ]));
    layout.focus(&"b").expect("focus");
    layout.set_mode(PanelMode::Accordion { hide: false });
    let harness = Harness::new(layout, 40, 20);
    let _ = harness.render();
    harness.mouse(MouseEventKind::Down(MouseButton::Left), 5, 0);
    harness.mouse(MouseEventKind::Drag(MouseButton::Left), 30, 10);
    assert_eq!(harness.layout.borrow().dragging(), Some(&"a"));
    assert_eq!(harness.layout.borrow().focused(), Some(&"b"));
    harness.mouse(MouseEventKind::Up(MouseButton::Left), 30, 10);
    assert!(harness.layout.borrow().dragging().is_none());
}

/// A harness whose bodies the test paints itself.
fn app_painted(key: &'static str) -> PanelContent<'static> {
    PanelContent::painted_by_app(key)
}

#[test]
fn apps_painting_bodies_get_frames_and_learn_where_events_land() {
    let mut harness = Harness::new(two(), 50, 8);
    harness.content = app_painted;
    let area = Rect::new(4, 2, 50, 8);
    let component = harness.component();
    let frame = component.frame_at(area);
    assert_eq!(frame.area(), area);
    assert_eq!(frame.body(&"left"), Some(Rect::new(5, 3, 18, 6)));
    assert_eq!(frame.arrangement.panels[0].rect, Rect::new(4, 2, 20, 8));
    // A press on a body is the body's; on a title row, the chrome's.
    let press = |x, y| {
        Event::Mouse(MouseEvent::new(
            MouseEventKind::Down(MouseButton::Left),
            Point::new(x, y),
        ))
    };
    let routed = component.event_at(&press(30, 5), area);
    assert_eq!(routed.hit, Some(PanelHit::Body("right")));
    assert!(routed.chrome_changed, "focus moved");
    let routed = component.event_at(&press(8, 2), area);
    assert!(routed.is_chrome());
    assert!(harness.layout.borrow().gesture_active());
    // The rest of the gesture is the chrome's, wherever the pointer goes.
    let release = Event::Mouse(MouseEvent::new(
        MouseEventKind::Up(MouseButton::Left),
        Point::new(30, 5),
    ));
    assert!(component.event_at(&release, area).is_chrome());
    assert!(!harness.layout.borrow().gesture_active());
    // Hovering a panel shows its controls: the chrome changes, the move is the body's.
    let version = harness.layout.borrow().chrome_version();
    let hover = Event::Mouse(MouseEvent::new(MouseEventKind::Move, Point::new(30, 5)));
    let routed = component.event_at(&hover, area);
    assert_eq!(routed.body(), Some(&"right"));
    assert!(routed.chrome_changed);
    assert_ne!(harness.layout.borrow().chrome_version(), version);
    assert!(!component.event_at(&hover, area).chrome_changed);
    // Outside the layout, nothing.
    let outside = Event::Mouse(MouseEvent::new(MouseEventKind::Move, Point::new(1, 1)));
    assert_eq!(component.event_at(&outside, area).hit, None);
    // Keys: the keymap's are the chrome's, the rest the focused body's.
    assert!(component.event_at(&Event::Key(ctrl_w()), area).is_chrome());
    let plain = Event::Key(KeyStroke::simple(KeyCode::Char('x')));
    assert_eq!(
        component.event_at(&plain, area).hit,
        Some(PanelHit::Body("left"))
    );
}

#[test]
fn frames_give_bare_panels_their_whole_place() {
    let layout = two().with_spec(&"left", PanelSpec::new().bare(true));
    let mut harness = Harness::new(layout, 50, 8);
    harness.content = app_painted;
    let component = harness.component();
    let frame = component.frame_at(Rect::new(0, 0, 50, 8));
    assert_eq!(frame.body(&"left"), Some(Rect::new(0, 0, 20, 8)));
    assert_eq!(frame.hit(Point::new(3, 0)), Some(PanelHit::Body("left")));
    // Minimized panels have no body.
    drop(component);
    harness
        .layout
        .borrow_mut()
        .set_minimized(&"right", true)
        .expect("minimize");
    let component = harness.component();
    let frame = component.frame_at(Rect::new(0, 0, 50, 8));
    assert_eq!(frame.body(&"right"), None);
}

#[test]
fn overlays_paint_the_drop_preview_over_bodies_painted_after() {
    let mut harness = Harness::new(two(), 50, 8);
    harness.content = app_painted;
    let area = Rect::new(0, 0, 50, 8);
    let component = harness.component();
    let _ = component.frame_at(area);
    let drag = |kind, x, y| Event::Mouse(MouseEvent::new(kind, Point::new(x, y)));
    let _ = component.event_at(&drag(MouseEventKind::Down(MouseButton::Left), 8, 0), area);
    let routed = component.event_at(&drag(MouseEventKind::Drag(MouseButton::Left), 35, 4), area);
    assert!(routed.is_chrome() && routed.chrome_changed);
    let preview = harness.layout.borrow().drop_preview().expect("preview");
    let mut buffer = Buffer::empty(area);
    let mut frame = Frame::new(&mut buffer);
    {
        let mut cx = PaintCx::new(&mut frame);
        let painted = component.paint_at(&mut cx, area);
        // The application paints a body over the preview, then the overlays.
        let body = painted.body(&"right").expect("body");
        cx.fill(
            bmux_tui::paint::LocalRect::new(
                i32::from(body.x),
                i64::from(body.y),
                body.width,
                body.height,
            ),
            "x",
            bmux_tui::style::Style::new(),
        );
        component.paint_overlays_at(&mut cx, area);
    }
    let cell = buffer
        .get(Point::new(preview.x + 1, preview.y + 1))
        .expect("cell");
    assert_eq!(cell.symbol.to_string(), "x");
    assert_eq!(cell.style.bg, PanelChrome::default().drop.bg);
}

#[test]
fn padded_titles_are_not_padded_again_as_tabs() {
    let mut harness = Harness::new(
        PanelLayout::new(row([stack(["a", "b"]), panel("c")])),
        40,
        5,
    );
    harness.content = |key| PanelContent::new(format!(" {key} "), TextBlock::new(""));
    let (rows, _) = harness.render();
    assert!(rows[0].contains(" a │ b "), "{}", rows[0]);
}

#[test]
fn cramped_relocations_move_a_panel_when_it_no_longer_fits() {
    let mut layout = PanelLayout::new(row([panel("doc").fill(), panel("side")]))
        .with_spec(&"doc", PanelSpec::new().min_width(40))
        .with_spec(&"side", PanelSpec::new().min_width(30));
    layout.set_relocation(
        &"side",
        Some(Relocation::when_cramped(Target::Edge {
            of: "doc",
            side: Direction::Down,
        })),
    );
    let wide = layout.arrange(Rect::new(0, 0, 70, 20));
    assert_eq!(wide.relocated, [] as [&str; 0]);
    let narrow = layout.arrange(Rect::new(0, 0, 69, 20));
    assert_eq!(narrow.relocated, ["side"]);
    assert_eq!(narrow.panel(&"side").expect("shown").rect.width, 69);
}

#[test]
fn kept_shown_clears_without_closing() {
    let mut layout = two().with_spec(&"right", PanelSpec::new().auto_hide_below(60));
    let area = Rect::new(0, 0, 50, 5);
    layout.reveal(&"right").expect("reveal");
    assert!(layout.arrange(area).shows(&"right"));
    layout.set_kept_shown(&"right", false);
    assert!(!layout.is_kept_shown(&"right"));
    assert!(!layout.arrange(area).shows(&"right"));
    assert!(!layout.is_closed(&"right"));
    layout.set_kept_shown(&"right", true);
    assert!(layout.arrange(area).shows(&"right"));
}

#[test]
fn groups_follow_their_members_maximum_size() {
    let layout = PanelLayout::new(column([row([panel("a"), panel("b")]), panel("c").fill()]))
        .with_options(gap())
        .with_spec(&"a", PanelSpec::new().max_height(4))
        .with_spec(&"b", PanelSpec::new().max_height(6));
    let arrangement = layout.arrange(Rect::new(0, 0, 20, 20));
    assert_eq!(arrangement.panel(&"b").expect("b").rect.height, 6);
    assert_eq!(arrangement.panel(&"c").expect("c").rect.height, 13);
}

#[test]
fn absent_and_closed_panels_move_and_resize() {
    let mut layout = three();
    let area = Rect::new(0, 0, 32, 5);
    layout.arrange_in(area);
    layout.set_present(&"c", false);
    layout
        .move_panel(&"c", &Target::Root(Direction::Left))
        .expect("move absent");
    assert_eq!(layout.keys(), ["c", "a", "b"]);
    assert_eq!(layout.focused(), Some(&"a"), "focus stays on a shown panel");
    layout.resize(&"c", None, 4).expect("resize absent");
    assert_eq!(layout.requested_size(&"c"), Some(Size::cells(14)));
    assert!(!layout.is_present(&"c"));
    assert!(!layout.is_default_size(&"c"));
    layout.close(&"a").expect("close");
    layout.resize(&"a", None, -2).expect("resize closed");
    assert!(layout.is_closed(&"a"));
    // `c` grew into `a` (10 to 6 cells), and `a` shrinks by 2 more.
    assert_eq!(layout.requested_size(&"a"), Some(Size::cells(4)));
}

#[test]
fn docking_by_drag_keeps_a_panels_cells_along_the_same_axis() {
    // The first dock beside a panel keeps the moved panel's columns.
    let mut layout = PanelLayout::new(row([
        panel("chat").fill(),
        panel("side").size(Size::cells(36)),
    ]));
    layout
        .move_panel(
            &"side",
            &Target::Edge {
                of: "chat",
                side: Direction::Left,
            },
        )
        .expect("dock");
    assert_eq!(layout.keys(), ["side", "chat"]);
    assert_eq!(layout.requested_size(&"side"), Some(Size::cells(36)));
    let arrangement = layout.arrange(Rect::new(0, 0, 160, 20));
    assert_eq!(arrangement.panel(&"side").expect("side").rect.width, 36);
    // Joining a group along the same axis keeps them too.
    let mut layout = three();
    layout
        .move_panel(
            &"c",
            &Target::Edge {
                of: "a",
                side: Direction::Left,
            },
        )
        .expect("dock");
    assert_eq!(layout.requested_size(&"c"), Some(Size::cells(10)));
    // Across the axis, columns are not rows: an even split.
    layout
        .move_panel(
            &"c",
            &Target::Edge {
                of: "b",
                side: Direction::Down,
            },
        )
        .expect("dock");
    assert_eq!(layout.requested_size(&"c"), Some(Size::weight(1)));
}

#[test]
fn unstackable_panels_refuse_tabs() {
    let layout = two().with_spec(&"left", PanelSpec::new().stackable(false));
    assert!(!layout.can_move(&"left", &Target::Stack("right")));
    assert!(!layout.can_move(&"right", &Target::Stack("left")));
    assert!(layout.can_move(
        &"right",
        &Target::Edge {
            of: "left",
            side: Direction::Down
        }
    ));
}

#[test]
fn group_options_change_on_a_loaded_tree_and_saves_map_keys() {
    let mut layout = PanelLayout::new(row([panel("a"), column([panel("b"), panel("c")])]));
    layout
        .update_group(&"b", |group| group.set_stack_below(Some(10)))
        .expect("update");
    assert_eq!(
        layout.update_group(&"b", |group| group.set_stack_below(Some(10))),
        Err(PanelRefusal::Unchanged)
    );
    let Node::Group(root) = layout.root() else {
        panic!("a row");
    };
    let Node::Group(inner) = root.members()[1].node() else {
        panic!("a column");
    };
    assert_eq!(inner.stack_below(), Some(10));
    assert!(layout.update_groups(|group| group.set_grow_focused(Some(2))));
    let save = layout.save().map_keys(str::to_uppercase);
    assert_eq!(save.snapshot.focus.as_deref(), Some("A"));
    let mut keys = Vec::new();
    tree::keys(&save.snapshot.root, &mut keys);
    assert_eq!(keys, ["A", "B", "C"]);
    assert!(layout.is_default_size(&"a"));
    layout.set_size(&"a", Size::cells(5)).expect("size");
    assert!(!layout.is_default_size(&"a"));
}

#[test]
fn remembering_groups_keep_their_last_focused_member() {
    let mut layout = PanelLayout::new(row([
        column([panel("s1"), panel("s2"), panel("s3")]).remember_focus(),
        panel("main"),
    ]))
    .with_options(gap());
    let area = Rect::new(0, 0, 40, 20);
    let shapes = |layout: &PanelLayout<&'static str>| {
        layout
            .arrange(area)
            .panels
            .iter()
            .map(|panel| panel.shape)
            .collect::<Vec<_>>()
    };
    layout.set_mode(PanelMode::Accordion { hide: false });
    // A new layout focuses its first panel, which the group remembers.
    layout.focus(&"main").expect("focus");
    assert_eq!(
        shapes(&layout),
        [
            PanelShape::Normal,
            PanelShape::Row,
            PanelShape::Row,
            PanelShape::Normal
        ]
    );
    layout.focus(&"s2").expect("focus");
    layout.focus(&"main").expect("focus");
    assert_eq!(
        shapes(&layout),
        [
            PanelShape::Row,
            PanelShape::Normal,
            PanelShape::Row,
            PanelShape::Normal
        ]
    );
    // grow_focused keeps growing the remembered member too.
    let mut layout = PanelLayout::new(row([
        column([panel("s1"), panel("s2")])
            .grow_focused(3)
            .remember_focus(),
        panel("main"),
    ]))
    .with_options(gap());
    layout.focus(&"s2").expect("focus");
    layout.focus(&"main").expect("focus");
    let arrangement = layout.arrange(Rect::new(0, 0, 40, 21));
    assert_eq!(arrangement.panel(&"s2").expect("s2").rect.height, 15);
}

#[test]
fn zoom_reports_mode_changes_and_leaves_on_double_click_or_minimize() {
    let mut layout = two();
    layout.focus(&"right").expect("focus");
    layout.set_mode(PanelMode::Zoom);
    assert!(
        layout
            .drain_events()
            .contains(&PanelEvent::ModeChanged(PanelMode::Zoom))
    );
    layout.set_minimized(&"right", true).expect("minimize");
    assert_eq!(layout.mode(), PanelMode::Normal);
    assert!(
        layout
            .drain_events()
            .contains(&PanelEvent::ModeChanged(PanelMode::Normal))
    );
    layout.set_minimized(&"right", false).expect("restore");
    layout.set_mode(PanelMode::Zoom);
    let harness = Harness::new(layout, 50, 6);
    harness.mouse(MouseEventKind::Down(MouseButton::Left), 30, 0);
    harness.mouse(MouseEventKind::Up(MouseButton::Left), 30, 0);
    harness.mouse(MouseEventKind::Down(MouseButton::Left), 30, 0);
    assert_eq!(harness.layout.borrow().mode(), PanelMode::Normal);
    assert_eq!(harness.layout.borrow().maximized(), None);
}

#[test]
fn dividers_beside_a_bare_panel_cover_the_bordered_ones_border() {
    let options = PanelLayoutOptions {
        side_by_side_overlay: Some((0, 1)),
        ..PanelLayoutOptions::default()
    };
    let area = Rect::new(0, 0, 100, 20);
    for side in [Direction::Left, Direction::Right] {
        let mut layout = PanelLayout::new(row([
            panel("chat").fill(),
            panel("side").size(Size::cells(30)),
        ]))
        .with_options(options)
        .with_spec(&"chat", PanelSpec::new().bare(true));
        layout
            .move_panel(&"side", &Target::Edge { of: "chat", side })
            .expect("dock");
        let arrangement = layout.arrange(area);
        let side_rect = arrangement.panel(&"side").expect("side").rect;
        let border = if side == Direction::Left {
            side_rect.right() - 1
        } else {
            side_rect.x
        };
        assert_eq!(
            arrangement.dividers[0].rect,
            Rect::new(border, 0, 1, 20),
            "{side:?}"
        );
    }
}

#[test]
fn members_holding_groups_are_sized_by_a_key_inside() {
    let mut layout = PanelLayout::new(row([
        panel("doc").fill(),
        column([panel("guide"), panel("threads")]).size(Size::cells(30)),
    ]));
    assert_eq!(layout.requested_size_at(&"guide", 1), Some(Size::cells(30)));
    assert_eq!(
        layout.requested_size_at(&"guide", 2),
        None,
        "the root is no member"
    );
    layout
        .set_size_at(&"guide", 1, Size::cells(40))
        .expect("size the column");
    assert_eq!(
        layout.requested_size_at(&"threads", 1),
        Some(Size::cells(40))
    );
    assert!(!layout.is_default_size_at(&"guide", 1));
    assert!(layout.is_default_size(&"guide"));
    layout.reset_size_at(&"guide", 1).expect("reset the column");
    assert_eq!(layout.requested_size_at(&"guide", 1), Some(Size::cells(30)));
    assert_eq!(
        layout.reset_size_at(&"guide", 1),
        Err(PanelRefusal::Unchanged)
    );
}

#[test]
fn resetting_a_weight_after_a_drag_keeps_its_default_part() {
    let mut layout =
        PanelLayout::new(row([panel("a"), panel("b"), panel("c")])).with_options(gap());
    let area = Rect::new(0, 0, 32, 5);
    layout.arrange_in(area);
    layout.resize_divider(0, 4).expect("drag");
    let widths = |layout: &mut PanelLayout<&'static str>| {
        layout
            .arrange_in(area)
            .panels
            .iter()
            .map(|panel| panel.rect.width)
            .collect::<Vec<_>>()
    };
    assert_eq!(widths(&mut layout), [14, 6, 10]);
    layout.reset_size(&"a").expect("reset");
    // A third of the room again, the others keeping their proportion.
    assert_eq!(widths(&mut layout)[0], 10);
}

#[test]
fn right_titles_can_come_first_and_titles_keep_their_own_cells() {
    let mut harness = Harness::new(PanelLayout::new(panel("a")), 30, 4);
    harness.content = |_| {
        PanelContent::new("a rather long title here", TextBlock::new(""))
            .right_title("42%")
            .right_title_first()
            .min_title_width(4)
    };
    let (rows, _) = harness.render();
    assert!(rows[0].contains("42%"), "{}", rows[0]);
    assert!(rows[0].contains("a ra"), "{}", rows[0]);
    harness.content =
        |_| PanelContent::new("a rather long title here", TextBlock::new("")).right_title("42%");
    let (rows, _) = harness.render();
    assert!(!rows[0].contains("42%"), "{}", rows[0]);
}
