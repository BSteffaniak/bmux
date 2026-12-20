use bmux_arrange::{Arrangement, Direction, Input, Item, Options, arrange};
use bmux_color::Rgb;
use bmux_tui::buffer::Buffer;
use bmux_tui::frame::Frame;
use bmux_tui::geometry::{Point, Rect};
use bmux_tui::paint::{LocalRect, PaintCx};
use bmux_tui::style::{Color, Style};
use bmux_tui::subcell::SubcellRaster;

use super::{Connector, ConnectorFlow, ConnectorInk, ConnectorLayer, ItemBounds};

/// Braille dots of each dot row, both columns.
const ROWS: [u8; 4] = [0x01 | 0x08, 0x02 | 0x10, 0x04 | 0x20, 0x40 | 0x80];
/// Braille dots of each dot column, all rows.
const COLUMNS: [u8; 2] = [0x01 | 0x02 | 0x04 | 0x40, 0x08 | 0x10 | 0x20 | 0x80];
/// The right arrowhead (`⠗`): three dots tall on the left, its tip on dot row 1.
const RIGHT: u8 = 0x17;
/// The downward arrowhead (`⡤`): its tip on dot column 0 of the bottom row, its base the two
/// dots of the row above (it never reaches into the cell to its left).
const DOWN: u8 = 0x40 | 0x04 | 0x20;
/// The left arrowhead (`⠺`): three dots tall on the right, its tip on dot row 1 of the left
/// column.
const LEFT: u8 = 0x02 | 0x08 | 0x10 | 0x20;
/// The upward arrowhead (`⠓`): its tip on dot column 0 of the top row, its base the two dots of
/// the row below.
const UP: u8 = 0x01 | 0x02 | 0x10;

const GREY: Rgb = Rgb::new(90, 90, 100);
const ACCENT: Rgb = Rgb::new(40, 160, 255);

/// A camera like bdag's: centred on world `(x, y)` over `viewport`.
fn camera(x: f64, y: f64, zoom: f64, viewport: Rect) -> impl Fn(f64, f64) -> (f64, f64) {
    let center = (
        f64::from(viewport.x) + f64::from(viewport.width) / 2.0,
        f64::from(viewport.y) + f64::from(viewport.height) / 2.0,
    );
    move |wx, wy| {
        (
            (wx - x).mul_add(zoom, center.0),
            (wy - y).mul_add(zoom, center.1),
        )
    }
}

/// The cell holding screen coordinate `v`.
fn floor(v: f64) -> i64 {
    // Test coordinates are on or near the screen.
    #[allow(clippy::cast_possible_truncation)]
    let cell = v.floor() as i64;
    cell
}

/// A warehouse-like set of linked items (bdag's big test graph): raw tables per region, cleaned
/// per region against a shared calendar, global marts, revenue, a report, and a few chains.
/// `size` gives each item's size by its index.
fn warehouse(direction: Direction, size: impl Fn(usize) -> (f64, f64)) -> Arrangement<usize, u8> {
    let mut input: Input<usize, u8> = Input {
        direction,
        options: Options {
            layer_gap: 14.0,
            item_gap: 2.0,
            connector_gap: 1.0,
            component_gap: 6.0,
            ..Options::default()
        },
        ..Input::default()
    };
    let mut add = |zone: u8| {
        let id = input.items.len();
        let (w, h) = size(id);
        input.items.push(Item::new(id, w, h).in_zones(vec![zone]));
        id
    };
    let calendar = add(3);
    let mut clean = Vec::new();
    let mut links = Vec::new();
    for region in 0..3 {
        for _ in 0..5 {
            let raw = add(region);
            let cleaned = add(region);
            clean.push(cleaned);
            links.push((raw, cleaned));
            links.push((calendar, cleaned));
        }
    }
    let mut marts = Vec::new();
    for table in 0..5 {
        let mart = add(4);
        marts.push(mart);
        for region in 0..3 {
            links.push((clean[region * 5 + table], mart));
        }
    }
    let revenue = add(4);
    links.extend([
        (marts[0], revenue),
        (marts[3], revenue),
        (calendar, revenue),
    ]);
    let report = add(5);
    links.extend([(revenue, report), (marts[1], report), (1, report)]);
    // Chains, whose connectors run straight into their arrowheads.
    for zone in 6..10 {
        let mut previous = add(zone);
        for _ in 0..4 {
            let next = add(zone);
            links.push((previous, next));
            previous = next;
        }
    }
    input.links = links;
    arrange(&input)
}

fn bounds(arrangement: &Arrangement<usize, u8>, item: usize) -> ItemBounds {
    let p = &arrangement.items[item];
    ItemBounds::new(p.x, p.y, p.size.width, p.size.height)
}

fn connectors(arrangement: &Arrangement<usize, u8>) -> Vec<Connector<'_>> {
    arrangement
        .connectors
        .iter()
        .map(|c| {
            Connector::new(
                &c.points,
                bounds(arrangement, c.from),
                bounds(arrangement, c.to),
                ConnectorInk::new(1, GREY),
            )
        })
        .collect()
}

fn masks(raster: &SubcellRaster) -> Vec<Vec<u8>> {
    (0..raster.height())
        .map(|y| (0..raster.width()).map(|x| raster.mask(x, y)).collect())
        .collect()
}

/// The single dot row (or column) of `lines` a mask lies on, if it lies on one.
fn line_of(mask: u8, lines: &[u8]) -> Option<usize> {
    lines.iter().position(|line| mask != 0 && mask & !line == 0)
}

/// Pan a left-to-right arrangement vertically by fractions of a cell and check every straight
/// run into a right arrowhead lies on the tip's dot row 1.
fn check_right_arrowheads(arrangement: &Arrangement<usize, u8>, zoom: f64) {
    let viewport = Rect::new(1, 1, 160, 44);
    let routes = connectors(arrangement);
    let b = arrangement.bounds;
    let (x, mut y) = (
        f64::midpoint(b.min_x, b.max_x),
        f64::midpoint(b.min_y, b.max_y),
    );
    let (mut arrows, mut straight) = (0, 0);
    for step in 0..8 {
        y += 0.37 / zoom;
        let projection = camera(x, y, zoom, viewport);
        let layer = ConnectorLayer::new(&projection, viewport).arrowheads(true);
        let mut raster = layer.raster();
        layer.draw(&mut raster, &routes);
        for row in &masks(&raster) {
            for i in 2..row.len() {
                if row[i] != RIGHT {
                    continue;
                }
                arrows += 1;
                // A straight run into the arrow (two cells on one dot row; converging curves
                // still bend there) lies on the tip's row.
                let (near, far) = (line_of(row[i - 1], &ROWS), line_of(row[i - 2], &ROWS));
                if let Some(line) = near.filter(|_| near == far) {
                    straight += 1;
                    assert_eq!(
                        line, 1,
                        "step {step}: a straight run on dot row {line} meets ⠗"
                    );
                }
            }
        }
    }
    assert!(
        arrows > 10 && straight > 5,
        "{arrows} arrowheads, {straight} straight runs checked"
    );
}

#[test]
fn connectors_meet_their_arrowheads_at_any_camera_offset() {
    // bdag's `edges_meet_their_arrowheads_at_any_camera_offset`, on the connector layer: one
    // row per item (bdag's pills).
    let arrangement = warehouse(Direction::LeftToRight, |_| (30.0, 4.0));
    check_right_arrowheads(&arrangement, 1.0 / 4.0);
}

#[test]
fn ports_follow_each_items_own_size() {
    // Items of different heights: every connector still meets its arrowhead on dot row 1.
    let arrangement = warehouse(Direction::LeftToRight, |i| {
        (30.0, [4.0, 6.0, 9.0, 13.0][i % 4])
    });
    check_right_arrowheads(&arrangement, 0.21);
    // And each arrowhead sits in the cell left of its target, on the row holding its middle.
    let viewport = Rect::new(0, 0, 200, 60);
    let b = arrangement.bounds;
    let projection = camera(
        f64::midpoint(b.min_x, b.max_x),
        f64::midpoint(b.min_y, b.max_y),
        0.3,
        viewport,
    );
    let layer = ConnectorLayer::new(&projection, viewport).arrowheads(true);
    let mut raster = layer.raster();
    let routes = connectors(&arrangement);
    layer.draw(&mut raster, &routes);
    let mut checked = 0;
    for route in &routes {
        let target = route.target;
        let (sx, sy) = projection(target.x, target.y + target.height / 2.0);
        let (x, y) = (floor(sx + 0.5) - 1, floor(sy));
        assert_eq!(layer.port_line(target), y);
        if let (Ok(x), Ok(y)) = (u16::try_from(x), u16::try_from(y))
            && x < viewport.width
            && y < viewport.height
        {
            assert_eq!(raster.mask(x, y), RIGHT, "arrowhead at ({x}, {y})");
            checked += 1;
        }
    }
    assert!(checked > 20, "{checked} arrowheads");
}

#[test]
fn top_to_bottom_connectors_meet_downward_arrowheads() {
    let arrangement = warehouse(Direction::TopToBottom, |i| ([30.0, 24.0, 36.0][i % 3], 4.0));
    let viewport = Rect::new(2, 1, 150, 60);
    let routes = connectors(&arrangement);
    let b = arrangement.bounds;
    let zoom = 0.2;
    let (mut x, y) = (
        f64::midpoint(b.min_x, b.max_x),
        f64::midpoint(b.min_y, b.max_y),
    );
    let (mut arrows, mut straight) = (0, 0);
    for step in 0..8 {
        x += 0.29 / zoom;
        let projection = camera(x, y, zoom, viewport);
        let layer = ConnectorLayer::new(&projection, viewport)
            .flow(ConnectorFlow::TopToBottom)
            .arrowheads(true);
        let mut raster = layer.raster();
        layer.draw(&mut raster, &routes);
        let rows = masks(&raster);
        for route in &routes {
            let target = route.target;
            let (sx, sy) = projection(target.x + target.width / 2.0, target.y);
            assert_eq!(layer.port_line(target), floor(sx));
            let column = floor(sx) - i64::from(viewport.x);
            let row = floor(sy + 0.5) - 1 - i64::from(viewport.y);
            let (Ok(cx), Ok(cy)) = (usize::try_from(column), usize::try_from(row)) else {
                continue;
            };
            if cx >= rows[0].len() || cy < 2 || cy >= rows.len() {
                continue;
            }
            arrows += 1;
            assert_eq!(
                rows[cy][cx], DOWN,
                "step {step}: downward arrowhead at ({cx}, {cy})"
            );
            // A straight run into the arrow lies on the tip's dot column 0.
            let (near, far) = (
                line_of(rows[cy - 1][cx], &COLUMNS),
                line_of(rows[cy - 2][cx], &COLUMNS),
            );
            if let Some(line) = near.filter(|_| near == far) {
                straight += 1;
                assert_eq!(line, 0, "step {step}: a straight run on dot column {line}");
            }
        }
    }
    assert!(
        arrows > 20 && straight > 10,
        "{arrows} arrowheads, {straight} straight runs checked"
    );
}

#[test]
fn arrowheads_leave_neighbouring_cells_alone() {
    // A grey stroke on the dot column just left of each arrowhead's cell (downward) or on the
    // dot row just above it (rightward) keeps its dots and colour when the arrowhead is drawn.
    let viewport = Rect::new(0, 0, 30, 30);
    let projection = |x: f64, y: f64| (x, y);
    let source = ItemBounds::new(0.0, 0.0, 4.0, 4.0);
    let target = ItemBounds::new(10.0, 10.0, 4.0, 4.0);
    let points = [(2.0, 4.0), (12.0, 10.0)];
    let connector = [Connector::new(
        &points,
        source,
        target,
        ConnectorInk::new(1, ACCENT),
    )];
    for (flow, arrow, neighbour, mask) in [
        // Downward arrowhead in cell (12, 9); its tip on dot column 24, the neighbour's
        // right dot column is 23.
        (ConnectorFlow::TopToBottom, (12, 9), (11, 9), DOWN),
        // Rightward arrowhead in cell (9, 12); its tip on dot row 49, the neighbour above
        // ends at dot row 47.
        (ConnectorFlow::LeftToRight, (9, 12), (9, 11), RIGHT),
        // Leftward arrowhead in cell (14, 12), just right of the target; the neighbour above
        // ends at dot row 47.
        (ConnectorFlow::RightToLeft, (14, 12), (14, 11), LEFT),
        // Upward arrowhead in cell (12, 14), just below the target; its tip on dot column 24.
        (ConnectorFlow::BottomToTop, (12, 14), (11, 14), UP),
    ] {
        let layer = ConnectorLayer::new(&projection, viewport)
            .flow(flow)
            .arrowheads(true);
        let mut raster = layer.raster();
        let grey =
            bmux_tui::subcell::SubcellInk::new(Style::new().fg(Color::Rgb(GREY.r, GREY.g, GREY.b)))
                .priority(1);
        if flow.is_horizontal() {
            raster.dot_line((0, 47), (59, 47), grey);
        } else {
            raster.dot_line((23, 0), (23, 119), grey);
        }
        let (nx, ny) = neighbour;
        let before = (raster.mask(nx, ny), raster.ink(nx, ny));
        assert_ne!(before.0, 0, "{flow:?}: the stroke reaches the neighbour");
        layer.draw_arrowheads(&mut raster, &connector);
        assert_eq!(raster.mask(arrow.0, arrow.1), mask, "{flow:?}: arrowhead");
        assert_eq!(
            (raster.mask(nx, ny), raster.ink(nx, ny)),
            before,
            "{flow:?}: the neighbour keeps its dots and colour"
        );
    }
}

#[test]
fn top_to_bottom_gaps_curve_with_vertical_ends() {
    // From an item above to one below and to the right: the curve leaves and arrives
    // vertically, so dot rows near each end hold one dot, at that end's column.
    let points = [(10.0, 4.0), (30.0, 20.0)];
    let source = ItemBounds::new(0.0, 0.0, 20.0, 4.0);
    let target = ItemBounds::new(20.0, 20.0, 20.0, 4.0);
    let viewport = Rect::new(0, 0, 40, 30);
    let projection = |x: f64, y: f64| (x, y);
    let layer = ConnectorLayer::new(&projection, viewport).flow(ConnectorFlow::TopToBottom);
    let mut raster = layer.raster();
    layer.draw(
        &mut raster,
        &[Connector::new(
            &points,
            source,
            target,
            ConnectorInk::new(1, GREY),
        )],
    );
    let dots_on_row = |py: i64| {
        (0..80)
            .filter(|&px| raster.dot_at(px, py))
            .collect::<Vec<_>>()
    };
    // Dots are 0.5 cells across and 0.25 down: the route runs from dot (20, 16) to (60, 80).
    for py in 16..20 {
        assert_eq!(dots_on_row(py), [20], "dot row {py}");
    }
    for py in 77..80 {
        let row = dots_on_row(py);
        assert!(
            row.len() == 1 && (59..=60).contains(&row[0]),
            "dot row {py}: {row:?}"
        );
    }
    assert_eq!(dots_on_row(80), [60]);
    // Halfway, the curve crosses the middle column.
    assert!(dots_on_row(48).iter().any(|&px| (39..=41).contains(&px)));
}

#[test]
fn highlighted_connectors_win_shared_cells_in_any_order() {
    let points = [(0.0, 2.0), (20.0, 2.0)];
    let item = ItemBounds::new(0.0, 0.0, 1.0, 4.0);
    let viewport = Rect::new(0, 0, 10, 2);
    let projection = |x: f64, y: f64| (x / 2.0, y / 4.0);
    let plain = Connector::new(&points, item, item, ConnectorInk::new(1, GREY));
    let highlighted = Connector::new(&points, item, item, ConnectorInk::new(9, ACCENT));
    for routes in [[plain, highlighted], [highlighted, plain]] {
        let layer = ConnectorLayer::new(&projection, viewport);
        let mut raster = layer.raster();
        layer.draw(&mut raster, &routes);
        for x in 0..5 {
            let ink = raster.ink(x, 0).expect("a stroke");
            assert_eq!(ink.style.fg, Some(Color::Rgb(40, 160, 255)), "cell {x}");
        }
    }
}

#[test]
fn faded_inks_blend_toward_the_fade_colour() {
    let points = [(0.0, 0.5), (4.0, 0.5)];
    let item = ItemBounds::new(0.0, 0.0, 1.0, 1.0);
    let viewport = Rect::new(0, 0, 4, 1);
    let projection = |x: f64, y: f64| (x, y);
    let layer = ConnectorLayer::new(&projection, viewport).fade_toward(Rgb::new(0, 0, 0));
    let ink = |fade: f64| {
        let mut raster = layer.raster();
        let route = Connector::new(
            &points,
            item,
            item,
            ConnectorInk::new(1, Rgb::new(200, 100, 51)).faded(fade),
        );
        layer.draw(&mut raster, &[route]);
        raster.ink(0, 0).and_then(|ink| ink.style.fg)
    };
    assert_eq!(ink(0.0), Some(Color::Rgb(200, 100, 51)));
    // 0.7 of the way to black, each channel rounded.
    assert_eq!(ink(0.7), Some(Color::Rgb(60, 30, 15)));
    assert_eq!(ink(1.0), Some(Color::Rgb(0, 0, 0)));
}

#[test]
fn connectors_off_the_area_draw_nothing() {
    let viewport = Rect::new(5, 5, 20, 10);
    let projection = |x: f64, y: f64| (x, y);
    let layer = ConnectorLayer::new(&projection, viewport).arrowheads(true);
    let far = ItemBounds::new(-100.0, -100.0, 4.0, 4.0);
    let routes = [
        // Above, left of, below and right of the area.
        [(0.0, 0.0), (30.0, 2.0)],
        [(0.0, 0.0), (4.0, 20.0)],
        [(0.0, 16.0), (30.0, 40.0)],
        [(26.0, 0.0), (90.0, 40.0)],
    ];
    let connectors: Vec<_> = routes
        .iter()
        .map(|points| Connector::new(points, far, far, ConnectorInk::new(1, GREY)))
        .collect();
    let mut raster = layer.raster();
    layer.draw(&mut raster, &connectors);
    assert!(masks(&raster).iter().flatten().all(|&mask| mask == 0));
    // A route of one point draws no stroke, only its target's arrowhead.
    let target = ItemBounds::new(10.0, 8.0, 4.0, 4.0);
    layer.draw(
        &mut raster,
        &[Connector::new(
            &[(12.0, 9.0)],
            far,
            target,
            ConnectorInk::new(1, GREY),
        )],
    );
    let drawn: Vec<_> = masks(&raster)
        .into_iter()
        .flatten()
        .filter(|&mask| mask != 0)
        .collect();
    assert_eq!(drawn, [RIGHT]);
    assert_eq!(raster.mask(4, 5), RIGHT);
}

#[test]
fn far_off_cameras_do_not_overflow() {
    let viewport = Rect::new(0, 0, 20, 10);
    let points = [(0.0, 0.0), (10.0, 5.0)];
    let item = ItemBounds::new(0.0, 0.0, 4.0, 4.0);
    for zoom in [1e-300, 1e300, f64::MAX] {
        let projection = camera(1e300, -1e300, zoom, viewport);
        for flow in [ConnectorFlow::LeftToRight, ConnectorFlow::TopToBottom] {
            let layer = ConnectorLayer::new(&projection, viewport)
                .flow(flow)
                .arrowheads(true);
            let mut raster = layer.raster();
            layer.draw(
                &mut raster,
                &[Connector::new(
                    &points,
                    item,
                    item,
                    ConnectorInk::new(1, GREY),
                )],
            );
            if zoom > 1.0 {
                // Everything projects to infinity: nothing to draw.
                assert!(masks(&raster).iter().flatten().all(|&mask| mask == 0));
            }
        }
    }
}

#[test]
fn connectors_paint_under_items() {
    // The draw-order contract: connectors first, then items over them; cells without dots are
    // left as they were.
    let points = [(0.0, 2.0), (16.0, 2.0)];
    let item = ItemBounds::new(0.0, 0.0, 1.0, 4.0);
    let viewport = Rect::new(1, 0, 8, 1);
    let projection = |x: f64, y: f64| (x / 2.0 + 1.0, y / 4.0);
    let layer = ConnectorLayer::new(&projection, viewport);
    let mut buffer = Buffer::empty(Rect::new(0, 0, 10, 1));
    buffer.fill(Rect::new(0, 0, 10, 1), "z", Style::new());
    let mut frame = Frame::new(&mut buffer);
    PaintCx::new(&mut frame).with_child(0, 0, LocalRect::terminal(Rect::new(0, 0, 10, 1)), |cx| {
        layer.paint(
            cx,
            &[Connector::new(
                &points,
                item,
                item,
                ConnectorInk::new(1, GREY),
            )],
        );
        cx.set_cell(4, 0, "I", Style::new());
    });
    let row: String = (0..10)
        .map(|x| {
            frame
                .buffer()
                .get(Point::new(x, 0))
                .map_or_else(String::new, |cell| cell.symbol.as_str().to_owned())
        })
        .collect();
    assert_eq!(row, "z⠤⠤⠤I⠤⠤⠤⠤z");
}
