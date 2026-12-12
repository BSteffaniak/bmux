//! Frame snapshots of the `world_showcase` example's key states (the fitted gallery, a panel
//! faced head-on and drawn exactly, an orbited view in perspective, a click through it), input
//! routing through the perspective, the floor's detail by distance, degenerate cameras, and the
//! picture cache drawing the same bytes as painting.

#![warn(clippy::all, clippy::pedantic, clippy::nursery)]

mod frame_snapshot_support;

#[path = "../examples/world_showcase/scene.rs"]
mod scene;
// The scene uses part of the shared support.
#[allow(dead_code)]
#[path = "../examples/showcase_support/mod.rs"]
mod support;

use std::time::Instant;

use bmux_keyboard::{KeyCode, KeyStroke};
use bmux_tui::buffer::Buffer;
use bmux_tui::event::{Event, MouseButton, MouseEvent, MouseEventKind};
use bmux_tui::frame::Frame;
use bmux_tui::geometry::{Point, Rect};
use bmux_tui::paint::PaintCx;
use bmux_tui::picture::cache::PictureCacheConfig;
use bmux_tui::projection::ProjectionClass;
use bmux_tui::terminal::Terminal;
use bmux_tui_components::plane::{DetailLevel, DetailThresholds};
use bmux_tui_components::world::{Culled, OrbitCamera, SurfaceId};

use scene::{Content, FLOOR_ID, Showcase};

const AREA: Rect = Rect::new(0, 0, 120, 40);

/// Paint the showcase and check its frame against `tests/frame_snapshots/{name}.snap`.
fn check(showcase: &mut Showcase, name: &str) {
    let mut buffer = Buffer::empty(AREA);
    let mut frame = Frame::new(&mut buffer);
    showcase.render(&mut PaintCx::new(&mut frame), AREA);
    frame_snapshot_support::check(name, &frame);
}

/// Paint the showcase once without checking anything.
fn paint(showcase: &mut Showcase) {
    let mut buffer = Buffer::empty(AREA);
    let mut frame = Frame::new(&mut buffer);
    showcase.render(&mut PaintCx::new(&mut frame), AREA);
}

fn key(showcase: &mut Showcase, code: KeyCode) {
    let _ = showcase.handle(&Event::Key(KeyStroke::simple(code)), Instant::now());
}

/// A click (press and release) at `point`.
fn click(showcase: &mut Showcase, point: Point) {
    let now = Instant::now();
    for kind in [
        MouseEventKind::Down(MouseButton::Left),
        MouseEventKind::Up(MouseButton::Left),
    ] {
        let _ = showcase.handle(&Event::Mouse(MouseEvent::new(kind, point)), now);
    }
}

/// The terminal cells of `id` in the last paint, with the local cell each shows.
fn cells(showcase: &Showcase, id: SurfaceId) -> Vec<(Point, Point)> {
    let layout = showcase.layout.as_ref().expect("painted");
    let viewport = layout.viewport();
    let mut cells = Vec::new();
    for y in viewport.y..viewport.bottom() {
        for x in viewport.x..viewport.right() {
            let point = Point::new(x, y);
            if let Some((placed, local)) = layout.surface_at(point)
                && placed.id == id
            {
                cells.push((point, local));
            }
        }
    }
    cells
}

/// An orbited view: two steps right and one up from the fitted camera.
fn orbited() -> Showcase {
    let mut showcase = Showcase::new();
    paint(&mut showcase);
    key(&mut showcase, KeyCode::Right);
    key(&mut showcase, KeyCode::Right);
    key(&mut showcase, KeyCode::Down);
    showcase
}

#[test]
fn the_fitted_gallery() {
    let mut showcase = Showcase::new();
    check(&mut showcase, "world_showcase_fitted");
    let layout = showcase.layout.as_ref().expect("painted");
    // The front panels and the floor are drawn; panels facing away are culled.
    assert!(layout.placed().len() >= 3, "{:?}", layout.culled());
    assert!(
        layout
            .culled()
            .iter()
            .all(|(_, why)| *why == Culled::BackFace),
        "{:?}",
        layout.culled()
    );
    // The floor is drawn first, under everything.
    assert_eq!(layout.placed()[0].id, FLOOR_ID);
    for placed in &layout.placed()[1..] {
        assert_eq!(
            placed.view.projection().class(),
            ProjectionClass::Projective
        );
    }
}

#[test]
fn a_panel_faced_head_on_is_drawn_cell_for_cell() {
    let mut showcase = Showcase::new();
    paint(&mut showcase);
    key(&mut showcase, KeyCode::Tab);
    check(&mut showcase, "world_showcase_faced");
    // The whole frame replays from pictures, and draws from the picture cache, exactly as it
    // paints.
    frame_snapshot_support::check_replay("world_showcase_faced", AREA.width, AREA.height, |cx| {
        showcase.render(cx, AREA);
    });
    assert_eq!(
        showcase.class(Content::Table.id()),
        Some(ProjectionClass::IntegerTranslate)
    );
}

#[test]
fn an_orbited_view_in_perspective() {
    let mut showcase = orbited();
    check(&mut showcase, "world_showcase_orbited");
    frame_snapshot_support::check_replay("world_showcase_orbited", AREA.width, AREA.height, |cx| {
        showcase.render(cx, AREA);
    });
    assert_eq!(
        showcase.class(Content::Table.id()),
        Some(ProjectionClass::Projective)
    );
}

#[test]
fn a_click_through_perspective_selects_the_row_it_shows() {
    // Head-on, a click on a body row's cell selects some row.
    let mut faced = Showcase::new();
    paint(&mut faced);
    key(&mut faced, KeyCode::Tab);
    paint(&mut faced);
    let faced_cells = cells(&faced, Content::Table.id());
    let mut showcase = orbited();
    paint(&mut showcase);
    let orbited_cells = cells(&showcase, Content::Table.id());
    assert!(orbited_cells.len() > 100, "{}", orbited_cells.len());
    // Every local row the orbited table shows selects the same row as the same local cell
    // clicked head-on.
    let mut checked = 0;
    for local_row in 3..12_u16 {
        let Some((point, local)) = orbited_cells
            .iter()
            .find(|(_, local)| local.y == local_row && (4..30).contains(&local.x))
            .copied()
        else {
            continue;
        };
        let (faced_point, _) = faced_cells
            .iter()
            .find(|(_, cell)| *cell == local)
            .copied()
            .expect("head-on shows every cell");
        click(&mut faced, faced_point);
        click(&mut showcase, point);
        assert_eq!(
            showcase.selected_row(),
            faced.selected_row(),
            "local {local:?}"
        );
        checked += 1;
    }
    assert!(checked >= 4, "{checked}");
    assert_eq!(showcase.input.focused(), Some(Content::Table.id()));
    check(&mut showcase, "world_showcase_clicked");
}

#[test]
fn the_front_most_surface_takes_the_click() {
    for mut showcase in [Showcase::new(), orbited()] {
        paint(&mut showcase);
        let layout = showcase.layout.clone().expect("painted");
        let viewport = layout.viewport();
        let mut overlapping = 0;
        for y in viewport.y..viewport.bottom() {
            for x in viewport.x..viewport.right() {
                let point = Point::new(x, y);
                // Every surface showing the cell, in painter's order: the last one is on top.
                let showing: Vec<_> = layout
                    .placed()
                    .iter()
                    .filter_map(|p| p.to_local(point).map(|local| (p.id, local)))
                    .collect();
                let top = layout
                    .surface_at(point)
                    .map(|(placed, local)| (placed.id, local));
                assert_eq!(top, showing.last().copied(), "{point:?}");
                overlapping += usize::from(showing.len() > 1);
            }
        }
        // The floor runs on behind the panels.
        assert!(overlapping > 0, "surfaces overlap");
    }
}

#[test]
fn the_floor_details_near_items_and_coarsens_far_ones() {
    let mut showcase = Showcase::new();
    paint(&mut showcase);
    let layout = showcase.layout.as_ref().expect("painted");
    let view = &layout.surface(FLOOR_ID).expect("drawn").view;
    let detail = DetailThresholds::DEFAULT;
    // The floor's plane is at zoom 1: an item's level is the level at the floor's scale there.
    let level = |row: f64| {
        let scale = view
            .scale_at([30.0, row.mul_add(6.2, 3.0)])
            .expect("in front");
        detail.level(16.0, 4.0, scale)
    };
    let (far, near) = (level(0.0), level(4.0));
    assert!(
        matches!(near, DetailLevel::Live | DetailLevel::Reflowed),
        "{near:?}"
    );
    assert!(
        matches!(far, DetailLevel::Label | DetailLevel::Point),
        "{far:?}"
    );
}

#[test]
fn a_click_on_the_floor_selects_its_item() {
    let mut showcase = Showcase::new();
    paint(&mut showcase);
    // The cell showing the middle of the nearest row's middle card.
    let (point, _) = cells(&showcase, FLOOR_ID)
        .into_iter()
        .find(|(_, local)| local.x == 32 && local.y == 27)
        .expect("visible");
    click(&mut showcase, point);
    assert_eq!(
        showcase.floor_selected(),
        Some(bmux_tui_components::plane::ItemId(13))
    );
}

#[test]
fn degenerate_cameras_draw_safely() {
    for (name, camera) in [
        // Standing on the floor, looking down along it: it reaches behind the camera.
        (
            "inside",
            OrbitCamera {
                target: bmux_tui_components::world::Vec3::new(0.0, -1.0, 4.0),
                distance: 0.5,
                pitch: 0.5,
                ..OrbitCamera::DEFAULT
            },
        ),
        // Under the floor: it faces away.
        (
            "below",
            OrbitCamera {
                pitch: -0.4,
                distance: 9.0,
                ..OrbitCamera::DEFAULT
            },
        ),
        // Level with the floor: side-on.
        (
            "level",
            OrbitCamera {
                target: scene::floor().center,
                pitch: 0.0,
                distance: 12.0,
                ..OrbitCamera::DEFAULT
            },
        ),
        // A very wide and a very narrow field of view.
        (
            "wide",
            OrbitCamera {
                fov_y: 3.1,
                ..OrbitCamera::DEFAULT
            },
        ),
        (
            "narrow",
            OrbitCamera {
                fov_y: 1.0e-6,
                ..OrbitCamera::DEFAULT
            },
        ),
    ] {
        let mut showcase = Showcase::new();
        paint(&mut showcase);
        showcase.camera = camera;
        paint(&mut showcase);
        let layout = showcase.layout.as_ref().expect("painted");
        let floor = layout
            .culled()
            .iter()
            .find(|(id, _)| *id == FLOOR_ID)
            .map(|(_, why)| *why);
        match name {
            "below" => assert_eq!(floor, Some(Culled::BackFace), "{name}"),
            "level" => assert_eq!(floor, Some(Culled::Sideways), "{name}"),
            "inside" => {
                let placed = layout.surface(FLOOR_ID).expect("the floor is drawn");
                assert!(placed.view.crosses_clip_planes(), "{name}");
                assert!(
                    placed.view.corner_depths().iter().any(|z| *z < 0.0),
                    "{name}: part of the floor is behind the camera"
                );
                assert!(cells(&showcase, FLOOR_ID).len() > 500, "{name}");
            }
            _ => {}
        }
        if name == "inside" {
            check(&mut showcase, "world_showcase_inside");
        }
    }
}

#[test]
fn cached_frames_write_what_painting_writes() {
    let mut terminals = [Some(false), Some(true), None].map(|verify| {
        let mut terminal = Terminal::new(Vec::new(), AREA);
        terminal.set_picture_cache(verify.map(|verify| PictureCacheConfig {
            verify,
            ..PictureCacheConfig::DEFAULT
        }));
        (terminal, Showcase::new())
    });
    // Orbiting for a few frames, then still.
    for frame in 0..14 {
        for (terminal, showcase) in &mut terminals {
            if (2..8).contains(&frame) {
                key(showcase, KeyCode::Left);
            }
            terminal
                .draw(|cx| showcase.render(cx, AREA))
                .expect("drawn");
        }
        let plain = terminals[2].0.writer().clone();
        assert_eq!(terminals[0].0.writer(), &plain, "cached, frame {frame}");
        assert_eq!(terminals[1].0.writer(), &plain, "verified, frame {frame}");
    }
    let cached = terminals[0].0.picture_cache_stats().expect("a cache");
    assert!(cached.hits > 0, "{cached:?}");
    for (terminal, _) in &terminals[..2] {
        let stats = terminal.picture_cache_stats().expect("a cache");
        assert_eq!(stats.revision_mismatches, 0, "{stats:?}");
    }
}

#[test]
fn the_hud_and_help_fit_80_columns() {
    const NARROW: Rect = Rect::new(0, 0, 80, 24);
    let mut showcase = Showcase::new();
    let mut buffer = Buffer::empty(NARROW);
    let mut frame = Frame::new(&mut buffer);
    showcase.render(&mut PaintCx::new(&mut frame), NARROW);
    let snapshot = bmux_tui::snapshot::frame_snapshot(&frame);
    for (label, _) in scene::HUD {
        assert!(
            snapshot.contains(&format!("{label} ")),
            "HUD entry {label:?} missing:\n{snapshot}"
        );
    }
    for (key, action) in scene::KEYS {
        assert!(
            snapshot.contains(&format!("{key} {action}")),
            "help entry {key:?} {action:?} missing:\n{snapshot}"
        );
    }
}
