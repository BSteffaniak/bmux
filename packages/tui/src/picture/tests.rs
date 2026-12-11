//! Replay equals paint: differential tests of recording and replaying pictures, scene by scene
//! and operation by operation, plus budgets, channels, identity and projections.

use super::{CellReplayBlocker, PictureBudget, PictureError, PictureRecording, ReplayPath};
use crate::buffer::Buffer;
use crate::component::{Component, Constraints, LayoutCx, LayoutId, LayoutNode, LogicalSize};
use crate::frame::Frame;
use crate::geometry::{Point, Rect, Size};
use crate::hit::{HitRegion, HitRole};
use crate::image::{
    ImageBounds, ImageContribution, ImageFit, ImageKey, ImageLifecycle, ImagePayload,
    ImagePlacement,
};
use crate::paint::{LocalRect, PaintCx, SizedCell};
use crate::pointer::{PointerIntent, PointerShape};
use crate::selection::{SelectionCell, SelectionFragment, SelectionScope, SelectionTextRun};
use crate::semantic::{SemanticAccessibility, SemanticAction, SemanticRegion};
use crate::snapshot::{check_picture_replay, check_picture_replay_counts, frame_snapshot};
use crate::style::{Color, Modifier, Style};
use crate::text::{Line, Span};

/// The snapshot module's scene: a cell in every style field, a wide grapheme, a long grapheme,
/// and every metadata channel.
fn paint_everything(cx: &mut PaintCx<'_, '_>) {
    let link = cx.link("https://example.com/a", Some("a"));
    let mut linked = Style::new().fg(Color::Rgb(1, 2, 3)).bg(Color::Indexed(7));
    linked.link = link;
    cx.set_cell(0, 0, "a", linked);
    cx.set_cell(1, 0, "界", Style::new().add_modifier(Modifier::BOLD));
    cx.set_cell(
        3,
        0,
        "e\u{301}",
        Style::new()
            .add_modifier(Modifier::UNDERLINE | Modifier::UNDERLINE_CURLY)
            .underline_color(Color::BrightCyan),
    );
    cx.set_cursor_local(2, 1, true);
    cx.set_focus_scope(Some("dialog".into()));
    cx.push_hit(
        HitRegion::new("button", Rect::new(0, 1, 3, 1))
            .layer(2)
            .role(HitRole::Custom(9))
            .pointer_intent(PointerIntent::Shape(PointerShape::Pointer))
            .hoverable(true)
            .focusable(true)
            .tab_order(-1),
    );
    let mut label = SemanticRegion::new("label", Rect::new(0, 0, 4, 1), "text");
    label.accessibility = Some(SemanticAccessibility {
        label: Some("Label".to_owned()),
        selected: Some(true),
        actions: vec![SemanticAction::Activate],
        ..SemanticAccessibility::default()
    });
    cx.push_semantic(label);
    cx.push_selection_scope(SelectionScope::new("doc", Rect::new(0, 0, 6, 3)));
    cx.push_selection_fragment(SelectionFragment::new(
        "doc",
        "body",
        Rect::new(0, 2, 1, 1),
        0,
        0..1,
    ));
    cx.push_selection_text_run(SelectionTextRun::new(
        "doc",
        "body",
        Point::new(1, 2),
        1,
        vec![
            SelectionCell::new(0, 1, 1..2),
            SelectionCell::new(1, 2, 2..5),
        ]
        .into(),
    ));
    cx.push_image(image("img", Rect::new(4, 1, 2, 1), ImageFit::Stretch));
    cx.occlude_images(LocalRect::new(5, 1, 1, 1));
    cx.push_damage(LocalRect::new(0, 0, 2, 1));
    cx.hint_scroll(LocalRect::new(0, 0, 6, 3), 1);
}

fn image(key: &str, destination: Rect, fit: ImageFit) -> ImageContribution {
    ImageContribution::Present(ImagePlacement {
        key: ImageKey::new(key),
        payload: ImagePayload::Png {
            bytes: vec![1, 2, 3].into(),
            width: 4,
            height: 2,
        },
        destination,
        fit,
        allocation: None,
        clip: destination,
        lifecycle: ImageLifecycle::Frame,
        z: 0,
    })
}

/// A card: a filled background, a border drawn over it, text, a focusable hit and a selection
/// fragment. Everything is narrow, so it replays through its cells.
fn card(cx: &mut PaintCx<'_, '_>) {
    let surface = Style::new().fg(Color::White).bg(Color::Rgb(30, 30, 60));
    cx.fill(LocalRect::new(0, 0, 12, 4), " ", surface);
    for x in 0..12 {
        cx.set_cell(x, 0, "─", Style::new().fg(Color::Cyan));
        cx.set_cell(x, 3, "─", Style::new().fg(Color::Cyan));
    }
    cx.write_line(
        LocalRect::new(1, 1, 10, 1),
        &Line::from_spans([
            Span::styled("orders", Style::new().add_modifier(Modifier::BOLD)),
            Span::raw(" 42"),
        ]),
    );
    cx.replace_ascii_run(1, 2, b"silver", Style::new().fg(Color::Green));
    cx.replace_blanks(7, 2, 4, Style::new().bg(Color::Black));
    cx.restyle(LocalRect::new(0, 1, 3, 1), Style::new().fg(Color::Magenta));
    cx.push_hit(HitRegion::new("card", Rect::new(0, 0, 12, 4)).focusable(true));
    cx.push_selection_scope(SelectionScope::new("card", Rect::new(0, 0, 12, 4)));
    cx.push_selection_fragment(SelectionFragment::new(
        "card",
        "title",
        Rect::new(1, 1, 6, 1),
        0,
        0..6,
    ));
    cx.set_cursor_local(7, 1, true);
}

/// Text drawn over whatever is under it, and restyled cells it never wrote.
fn text_over_the_frame(cx: &mut PaintCx<'_, '_>) {
    cx.write_line(
        LocalRect::new(0, 0, 9, 1),
        &Line::from_spans([Span::styled("over", Style::new().fg(Color::Red))]),
    );
    cx.set_cell(5, 1, "x", Style::new().add_modifier(Modifier::UNDERLINE));
    cx.restyle(LocalRect::new(0, 2, 9, 1), Style::new().bg(Color::Blue));
    cx.write_symbols(1, 2, "ab");
    cx.with_style(Style::new().bg(Color::Green), |cx| {
        cx.write_line(LocalRect::new(2, 3, 5, 1), &Line::raw("inherit"));
    });
}

/// Every operation that interacts with the frame beyond its own cells.
fn frame_interactions(cx: &mut PaintCx<'_, '_>) {
    cx.fill(
        LocalRect::new(0, 0, 10, 5),
        "-",
        Style::new().fg(Color::Blue),
    );
    cx.write_line(LocalRect::new(0, 0, 10, 1), &Line::raw("wide 界 x"));
    cx.replace_cells(
        0,
        1,
        [
            SizedCell {
                symbol: "a",
                width: 1,
                style: Style::new(),
            },
            SizedCell {
                symbol: "語",
                width: 2,
                style: Style::new().fg(Color::Red),
            },
            SizedCell {
                symbol: "b",
                width: 1,
                style: Style::new(),
            },
        ],
    );
    cx.blend(
        LocalRect::new(0, 2, 10, 2),
        crate::blend::CellBlend {
            fade: 0.5,
            tint: Some((Color::Rgb(200, 0, 0), 0.25)),
            base: None,
            ink: None,
            fallback: Modifier::DIM,
        },
    );
    cx.move_cells(LocalRect::new(0, 0, 10, 4), 1);
    cx.paint_selection_highlights(&[Rect::new(2, 2, 3, 1)], Style::new().bg(Color::Yellow));
    cx.occlude(LocalRect::new(6, 3, 3, 2));
    cx.push_hit(HitRegion::new("after", Rect::new(0, 4, 4, 1)).focusable(true));
    cx.set_focus_scope(Some("inner".into()));
    cx.push_focus("focus-only", LocalRect::new(4, 4, 2, 1));
    cx.push_selection_scope(SelectionScope::new("inner", Rect::new(0, 0, 10, 5)));
    cx.declare_images();
    cx.push_image(image("contain", Rect::new(1, 3, 6, 2), ImageFit::Contain));
    cx.push_image(ImageContribution::Remove(ImageKey::new("gone")));
    cx.declare_metadata_availability(LocalRect::new(0, 0, 5, 5), false, true);
}

/// An occlusion over a picture's own metadata and the frame's, replayed through cells.
fn occluding(cx: &mut PaintCx<'_, '_>) {
    cx.fill(
        LocalRect::new(0, 0, 8, 3),
        " ",
        Style::new().bg(Color::Blue),
    );
    cx.push_hit(HitRegion::new("before", Rect::new(0, 0, 8, 3)));
    cx.occlude(LocalRect::new(2, 1, 3, 2));
    cx.write_line(LocalRect::new(2, 1, 3, 1), &Line::raw("top"));
    cx.push_hit(HitRegion::new("after", Rect::new(2, 1, 3, 1)));
}

/// Nested contexts with their own clips and origins (including negative ones).
fn nested(cx: &mut PaintCx<'_, '_>) {
    cx.fill(
        LocalRect::new(0, 0, 10, 4),
        " ",
        Style::new().bg(Color::Black),
    );
    cx.with_child(2, 1, LocalRect::new(0, 0, 5, 2), |cx| {
        cx.write_line(LocalRect::new(-1, 0, 9, 1), &Line::raw("clipped text"));
        cx.push_hit(HitRegion::new("nested", Rect::new(0, 0, 9, 2)));
        cx.with_child(-3, 1, LocalRect::new(3, 0, 4, 1), |cx| {
            cx.replace_ascii_run(0, 0, b"0123456789", Style::new().fg(Color::Red));
            cx.push_selection_fragment(SelectionFragment::new(
                "doc",
                "partial",
                Rect::new(2, 0, 4, 1),
                0,
                0..4,
            ));
            cx.push_selection_fragment(SelectionFragment::new(
                "doc",
                "whole",
                Rect::new(4, 0, 2, 1),
                1,
                0..2,
            ));
        });
    });
    cx.with_child(8, 3, LocalRect::new(0, 0, 4, 1), |cx| {
        cx.set_cursor_logical(2, 0, true);
        let link = cx.link("https://example.com/nested", None);
        let mut style = Style::new().fg(Color::Cyan);
        style.link = link;
        cx.write_line(
            LocalRect::new(0, 0, 4, 1),
            &Line::from_spans([Span::styled("link", style)]),
        );
    });
    cx.push_selection_text_run(SelectionTextRun::new(
        "doc",
        "run",
        Point::new(0, 3),
        2,
        (0..8)
            .map(|offset| {
                SelectionCell::new(offset, 1, usize::from(offset)..usize::from(offset) + 1)
            })
            .collect::<Vec<_>>()
            .into(),
    ));
}

/// A picture drawn inside another.
fn with_nested_picture(cx: &mut PaintCx<'_, '_>) {
    let inner = cx
        .record_picture(Rect::new(0, 0, 6, 2), |cx| {
            cx.fill(LocalRect::new(0, 0, 6, 2), " ", Style::new().bg(Color::Red));
            cx.write_line(LocalRect::new(0, 0, 6, 1), &Line::raw("inner"));
            cx.push_hit(HitRegion::new("inner", Rect::new(0, 0, 6, 2)));
        })
        .unwrap();
    cx.write_line(LocalRect::new(0, 0, 8, 1), &Line::raw("outer"));
    cx.draw_picture(&inner, 2, 1);
    cx.draw_picture(&inner, -3, 3);
}

/// A named scene of a size.
type Scene = (&'static str, Size, fn(&mut PaintCx<'_, '_>));

#[test]
fn replay_equals_paint_for_every_scene() {
    let scenes: [Scene; 7] = [
        ("everything", Size::new(6, 3), paint_everything),
        ("card", Size::new(12, 4), card),
        ("text over the frame", Size::new(9, 4), text_over_the_frame),
        ("frame interactions", Size::new(10, 5), frame_interactions),
        ("occluding", Size::new(8, 3), occluding),
        ("nested", Size::new(12, 4), nested),
        ("nested picture", Size::new(10, 5), with_nested_picture),
    ];
    for (name, size, paint) in scenes {
        check_picture_replay(name, size, paint);
    }
}

fn recorded(paint: impl FnOnce(&mut PaintCx<'_, '_>), size: Size) -> super::Picture {
    PictureRecording::new(Rect::new(0, 0, size.width, size.height))
        .record(paint)
        .unwrap()
}

#[test]
fn replay_takes_the_cells_path_where_it_is_exact() {
    assert_eq!(recorded(card, Size::new(12, 4)).cell_replay_blocker(), None);
    assert_eq!(
        recorded(text_over_the_frame, Size::new(9, 4)).cell_replay_blocker(),
        None
    );
    assert_eq!(
        recorded(occluding, Size::new(8, 3)).cell_replay_blocker(),
        None
    );
    assert_eq!(
        recorded(paint_everything, Size::new(6, 3)).cell_replay_blocker(),
        Some(CellReplayBlocker::WideGrapheme)
    );
    assert_eq!(
        recorded(with_nested_picture, Size::new(10, 5)).cell_replay_blocker(),
        Some(CellReplayBlocker::NestedPicture)
    );
    let blended = recorded(
        |cx| {
            cx.blend(
                LocalRect::new(0, 0, 2, 1),
                crate::blend::CellBlend {
                    fade: 0.5,
                    tint: None,
                    base: None,
                    ink: None,
                    fallback: Modifier::DIM,
                },
            );
        },
        Size::new(2, 1),
    );
    assert_eq!(
        blended.cell_replay_blocker(),
        Some(CellReplayBlocker::BlendedUnderlay)
    );
    let moved = recorded(
        |cx| cx.move_cells(LocalRect::new(0, 0, 2, 2), 1),
        Size::new(2, 2),
    );
    assert_eq!(
        moved.cell_replay_blocker(),
        Some(CellReplayBlocker::FrameDependent)
    );

    // These replay through cells at every placement over the blank and busy backgrounds with
    // tracked writes (4 placements x 2 backgrounds); the card, whose cells are all opaque, over
    // wide graphemes too.
    assert_eq!(check_picture_replay("card", Size::new(12, 4), card), 12);
    assert!(check_picture_replay("text", Size::new(9, 4), text_over_the_frame) >= 8);
    assert!(check_picture_replay("occluding", Size::new(8, 3), occluding) >= 8);
    // Recorded through a frame over blank cells, each keeps a picture that draws wherever the
    // cells path is exact (the harness compares every draw with the paint).
    for (name, size, counts) in [
        (
            "card",
            Size::new(12, 4),
            check_picture_replay_counts("card", Size::new(12, 4), card),
        ),
        (
            "text",
            Size::new(9, 4),
            check_picture_replay_counts("text", Size::new(9, 4), text_over_the_frame),
        ),
    ] {
        assert!(counts.through >= 8, "{name} {size:?}: {counts:?}");
    }
}

#[test]
fn a_fresh_frame_adopts_the_picture_tables() {
    let rich = Style::new().fg(Color::Red).underline_color(Color::Blue);
    // A wide grapheme is replayed through the operations; narrow rich cells through cells.
    let wide = recorded(
        |cx| cx.fill(LocalRect::new(0, 0, 4, 1), "界", rich),
        Size::new(4, 1),
    );
    let mut buffer = Buffer::empty(Rect::new(0, 0, 8, 2));
    let mut frame = Frame::new(&mut buffer);
    assert_eq!(
        PaintCx::new(&mut frame).draw_picture(&wide, 1, 0),
        ReplayPath::Operations
    );
    let picture = recorded(
        |cx| cx.fill(LocalRect::new(0, 0, 4, 1), "x", rich),
        Size::new(4, 1),
    );
    let mut buffer = Buffer::empty(Rect::new(0, 0, 8, 2));
    let mut frame = Frame::new(&mut buffer);
    assert_eq!(
        PaintCx::new(&mut frame).draw_picture(&picture, 1, 1),
        ReplayPath::Cells
    );
    drop(frame);
    assert!(std::ptr::eq(buffer.tables(), picture.buffer().tables()));
    assert_eq!(buffer.get(Point::new(2, 1)).unwrap().style, rich);
}

#[test]
fn links_replay_with_the_keys_the_frame_gives() {
    let paint = |cx: &mut PaintCx<'_, '_>| {
        let mut style = Style::new().fg(Color::Green);
        style.link = cx.link("https://example.com/x", None);
        cx.fill(LocalRect::new(0, 0, 3, 1), " ", Style::new());
        cx.write_line(
            LocalRect::new(0, 0, 3, 1),
            &Line::from_spans([Span::styled("abc", style)]),
        );
    };
    let picture = recorded(paint, Size::new(3, 1));
    assert_eq!(picture.links().iter().count(), 1);
    // A frame already holding the link gives the same key: cells replay as they are.
    let snapshot = |draw: bool| {
        let mut buffer = Buffer::empty(Rect::new(0, 0, 5, 1));
        let mut frame = Frame::new(&mut buffer);
        frame.link("https://example.com/x", None);
        let mut cx = PaintCx::new(&mut frame);
        if draw {
            assert_eq!(cx.draw_picture(&picture, 1, 0), ReplayPath::Cells);
        } else {
            cx.with_child(1, 0, LocalRect::new(0, 0, 3, 1), paint);
        }
        frame_snapshot(&frame)
    };
    assert_eq!(snapshot(true), snapshot(false));
}

#[test]
fn a_refused_link_is_remapped_to_none() {
    // Two links with the same key: a frame holding one refuses the other. A picture linking the
    // refused one replays its cells unlinked, as the paint would have painted them.
    let mut seen = std::collections::BTreeMap::new();
    let (first, second) = (0_u32..)
        .find_map(|n| {
            let uri = format!("https://example.com/{n}");
            let key = crate::link::LinkKey::of(&uri, None);
            seen.insert(key, uri.clone()).map(|other| (other, uri))
        })
        .unwrap();
    let paint = |cx: &mut PaintCx<'_, '_>| {
        let mut style = Style::new().fg(Color::Green);
        style.link = cx.link(&second, None);
        cx.fill(LocalRect::new(0, 0, 3, 1), " ", Style::new());
        cx.write_line(
            LocalRect::new(0, 0, 3, 1),
            &Line::from_spans([Span::styled("abc", style)]),
        );
        cx.set_cell(2, 0, "z", style);
    };
    let picture = recorded(paint, Size::new(3, 1));
    let snapshot = |draw: bool| {
        let mut buffer = Buffer::empty(Rect::new(0, 0, 5, 1));
        let mut frame = Frame::new(&mut buffer);
        assert!(frame.link(&first, None).is_some());
        let mut cx = PaintCx::new(&mut frame);
        if draw {
            assert_eq!(cx.draw_picture(&picture, 1, 0), ReplayPath::Operations);
        } else {
            cx.with_child(1, 0, LocalRect::new(0, 0, 3, 1), paint);
        }
        frame_snapshot(&frame)
    };
    let painted = snapshot(false);
    assert!(!painted.contains("link="), "{painted}");
    assert_eq!(snapshot(true), painted);
}

#[test]
fn budgets_bound_recording() {
    let too_large = PictureRecording::new(Rect::new(0, 0, 100, 100))
        .budget(PictureBudget {
            max_cells: 9_999,
            ..PictureBudget::DEFAULT
        })
        .record(|_| {});
    assert_eq!(
        too_large.unwrap_err(),
        PictureError::TooManyCells {
            cells: 10_000,
            max: 9_999
        }
    );
    let too_many = PictureRecording::new(Rect::new(0, 0, 4, 1))
        .budget(PictureBudget {
            max_operations: 3,
            ..PictureBudget::DEFAULT
        })
        .record(|cx| {
            for x in 0..4 {
                cx.set_cell(x, 0, "x", Style::new());
            }
        });
    assert_eq!(
        too_many.unwrap_err(),
        PictureError::TooManyOperations { max: 3 }
    );
    let too_big = PictureRecording::new(Rect::new(0, 0, 4, 1))
        .budget(PictureBudget {
            max_bytes: 1_000,
            ..PictureBudget::DEFAULT
        })
        .record(|cx| {
            cx.write_line(LocalRect::new(0, 0, 4, 1), &Line::raw("x".repeat(2_000)));
        });
    assert_eq!(
        too_big.unwrap_err(),
        PictureError::TooManyBytes { max: 1_000 }
    );
    // A raster that alone exceeds the bytes is refused before anything paints.
    let mut painted = false;
    let raster = PictureRecording::new(Rect::new(0, 0, 100, 10))
        .budget(PictureBudget {
            max_bytes: 1_000,
            ..PictureBudget::DEFAULT
        })
        .record(|_| painted = true);
    assert_eq!(
        raster.unwrap_err(),
        PictureError::TooManyBytes { max: 1_000 }
    );
    assert!(!painted);
    let fits = recorded(card, Size::new(12, 4));
    assert!(fits.bytes() > 12 * 4 * 16);
    assert_eq!(fits.operations(), 33);
}

#[test]
fn channels_are_kept_in_local_coordinates() {
    let picture = recorded(paint_everything, Size::new(6, 3));
    assert_eq!(picture.size(), Size::new(6, 3));
    assert_eq!(picture.cursor().unwrap().position, Point::new(2, 1));
    assert_eq!(picture.hits().regions()[0].area, Rect::new(0, 1, 3, 1));
    assert_eq!(picture.focus_scope().unwrap().as_str(), "dialog");
    assert_eq!(picture.semantics().regions().len(), 1);
    assert_eq!(picture.selection().scopes().len(), 1);
    assert_eq!(picture.selection().text_runs().len(), 1);
    assert_eq!(picture.images().len(), 1);
    assert_eq!(picture.occlusions(), &[(1, Rect::new(5, 1, 1, 1))]);
    assert_eq!(picture.damage(), &[Rect::new(0, 0, 2, 1)]);
    assert_eq!(picture.scroll_hints(), &[(Rect::new(0, 0, 6, 3), 1)]);
    assert_eq!(picture.moves(), &[]);
    assert_eq!(picture.metadata_availability(), &[]);
    assert!(!picture.images_declared());
    assert_eq!(picture.links().iter().count(), 1);
    assert_eq!(
        picture.buffer().row_symbols(0).as_deref(),
        Some("a界e\u{301}  ")
    );
    assert!(picture.same(&picture.clone()));
    assert_eq!(picture.identity(), None);
}

#[test]
fn components_record_with_their_identity_and_replay_as_painted() {
    struct Boxed;
    impl Component for Boxed {
        fn layout(&self, constraints: Constraints, _: &mut LayoutCx) -> LayoutNode {
            LayoutNode::leaf(
                LayoutId::new("boxed"),
                constraints.constrain(LogicalSize::new(6, 2)),
            )
        }
        fn paint(&self, layout: &LayoutNode, cx: &mut PaintCx<'_, '_>) {
            let width = u16::try_from(layout.size.width).unwrap_or(0);
            cx.fill(
                LocalRect::new(0, 0, width, 2),
                "#",
                Style::new().fg(Color::Red),
            );
            cx.push_hit(HitRegion::new("boxed", Rect::new(0, 0, width, 2)));
        }
        fn revision(&self) -> crate::component::ComponentRevision {
            crate::component::ComponentRevision::new(3, 7)
        }
    }
    let mut buffer = Buffer::empty(Rect::new(0, 0, 10, 4));
    let mut frame = Frame::new(&mut buffer);
    let mut cx = PaintCx::new(&mut frame);
    let picture = cx.record_component(&Boxed, Size::new(6, 2)).unwrap();
    let identity = picture.identity().unwrap();
    assert_eq!(identity.id, LayoutId::new("boxed"));
    assert_eq!(identity.paint_revision, 7);
    assert_eq!(cx.draw_picture(&picture, 2, 1), ReplayPath::Cells);
    assert_eq!(cx.draw_picture(&picture, 20, 1), ReplayPath::Clipped);
    let replayed = frame_snapshot(&frame);
    let mut buffer = Buffer::empty(Rect::new(0, 0, 10, 4));
    let mut frame = Frame::new(&mut buffer);
    PaintCx::new(&mut frame).paint_component(&Boxed, Rect::new(2, 1, 6, 2));
    assert_eq!(replayed, frame_snapshot(&frame));
}

#[test]
fn integer_translations_replay_exactly_and_other_projections_resample() {
    use crate::projection::Projection;
    let picture = recorded(card, Size::new(12, 4));
    let mut buffer = Buffer::empty(Rect::new(0, 0, 20, 8));
    let mut frame = Frame::new(&mut buffer);
    let mut cx = PaintCx::new(&mut frame);
    assert_eq!(
        cx.draw_picture_projected(&picture, &Projection::translate(3.0, 2.0).unwrap()),
        Ok(ReplayPath::Cells)
    );
    let replayed = frame_snapshot(&frame);
    let mut buffer = Buffer::empty(Rect::new(0, 0, 20, 8));
    let mut frame = Frame::new(&mut buffer);
    PaintCx::new(&mut frame).with_child(3, 2, LocalRect::new(0, 0, 12, 4), card);
    assert_eq!(replayed, frame_snapshot(&frame));
    let mut buffer = Buffer::empty(Rect::new(0, 0, 20, 8));
    let mut frame = Frame::new(&mut buffer);
    let mut cx = PaintCx::new(&mut frame);
    for projection in [
        Projection::scale(2.0).unwrap(),
        Projection::translate(0.5, 0.0).unwrap(),
        Projection::rotate(0.3).unwrap(),
    ] {
        assert_eq!(
            cx.draw_picture_projected(&picture, &projection),
            Ok(ReplayPath::Resampled)
        );
    }
    assert_eq!(
        cx.draw_picture_projected(&picture, &Projection::translate(40.5, 0.0).unwrap()),
        Ok(ReplayPath::Clipped)
    );
}

#[test]
fn pictures_with_offset_bounds_keep_local_coordinates() {
    let paint = |cx: &mut PaintCx<'_, '_>| {
        cx.fill(LocalRect::new(0, 0, 20, 10), "o", Style::new());
        cx.push_hit(HitRegion::new("all", Rect::new(0, 0, 20, 10)));
    };
    let picture = PictureRecording::new(Rect::new(4, 2, 5, 2))
        .record(paint)
        .unwrap();
    assert_eq!(picture.hits().regions()[0].area, Rect::new(4, 2, 5, 2));
    let mut buffer = Buffer::empty(Rect::new(0, 0, 12, 6));
    let mut frame = Frame::new(&mut buffer);
    PaintCx::new(&mut frame).draw_picture(&picture, 1, 1);
    assert_eq!(frame.hits().regions()[0].area, Rect::new(5, 3, 5, 2));
    assert_eq!(
        frame.buffer().row_symbols(3).as_deref(),
        Some("     ooooo  ")
    );
    drop(frame);
    let mut direct = Buffer::empty(Rect::new(0, 0, 12, 6));
    let mut frame = Frame::new(&mut direct);
    PaintCx::new(&mut frame).with_child(1, 1, LocalRect::new(4, 2, 5, 2), paint);
    drop(frame);
    assert_eq!(buffer, direct);
}

#[test]
fn image_allocations_follow_the_picture() {
    let paint = |cx: &mut PaintCx<'_, '_>| {
        let mut contain = image("contain", Rect::new(1, 0, 6, 3), ImageFit::Contain);
        if let ImageContribution::Present(placement) = &mut contain {
            placement.allocation = Some(ImageBounds {
                x: -2,
                y: -1,
                width: 12,
                height: 5,
            });
        }
        cx.push_image(contain);
    };
    check_picture_replay("image allocation", Size::new(8, 3), paint);
}

#[test]
fn pictures_are_shared_across_threads() {
    const fn shared<T: Send + Sync + Clone>() {}
    shared::<super::Picture>();
}

#[test]
fn cells_only_pictures_draw_through_cells_or_decline() {
    let paint_at = |paint: &dyn Fn(&mut PaintCx<'_, '_>), size: Size, over: bool| {
        let full = recorded(paint, size);
        let cells_only = PictureRecording::new(Rect::new(0, 0, size.width, size.height))
            .cells_only()
            .record(paint)
            .unwrap();
        // The cell operations are dropped, the metadata kept, and so is their text.
        assert!(cells_only.operations() <= full.operations());
        assert!(cells_only.bytes() <= full.bytes());
        assert_eq!(cells_only.buffer(), full.buffer());
        let draw = |picture: Option<&super::Picture>| {
            let mut buffer = Buffer::empty(Rect::new(0, 0, 16, 8));
            buffer.fill(Rect::new(0, 0, 16, 8), "·", Style::new().fg(Color::Green));
            let mut frame = Frame::new(&mut buffer);
            if over {
                crate::snapshot::track_paint_over(&mut frame);
            } else {
                crate::snapshot::track_writes(&mut frame);
            }
            let mut cx = PaintCx::new(&mut frame);
            let path = picture.and_then(|picture| cx.draw_picture_cells(picture, 2, 1));
            if path.is_none() {
                cx.with_child(2, 1, LocalRect::new(0, 0, size.width, size.height), |cx| {
                    paint(cx);
                });
            }
            (path, frame_snapshot(&frame))
        };
        let (path, replayed) = draw(Some(&cells_only));
        let (_, painted) = draw(None);
        assert_eq!(replayed, painted);
        (path, cells_only.operations(), full.operations())
    };
    // Exact through cells: drawn, holding only the metadata operations.
    let (path, kept, all) = paint_at(&card, Size::new(12, 4), false);
    assert_eq!(path, Some(ReplayPath::Cells));
    assert!(kept < all);
    // Over committed cells, or wide graphemes: declined, nothing drawn, the caller paints.
    assert_eq!(paint_at(&card, Size::new(12, 4), true).0, None);
    assert_eq!(paint_at(&paint_everything, Size::new(6, 3), false).0, None);
    // A frame that records a picture records the paint, not the cells-only picture.
    let picture = PictureRecording::new(Rect::new(0, 0, 12, 4))
        .cells_only()
        .record(card)
        .unwrap();
    let outer = PictureRecording::new(Rect::new(0, 0, 12, 4))
        .record(|cx| assert_eq!(cx.draw_picture_cells(&picture, 0, 0), None))
        .unwrap();
    assert_eq!(outer.operations(), 0);
}
