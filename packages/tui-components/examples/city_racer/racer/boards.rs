//! Billboards on gantries across the city's roads: live bmux components (the race standings as a table,
//! the player's laps as a bar chart, the speed as a gauge and a sparkline) on world surfaces,
//! drawn into the scene's depth buffer through `raster3d::SurfaceRaster`.
//!
//! The headline of each board is drawn in a 3 × 5 block font (`font.rs`), so it reads as
//! pixels from the chase camera, and the standings are the player's position and the racer
//! it chases in the same letters rather than a table; the smaller rows read when the board is near (and as text where
//! the board is seen cell for cell, `TextMode::Legible`). Where the boards stand is
//! chosen once per city: on gantries spanning the road, facing the traffic, at points spread
//! along the race route away from the start line (or around the start in free roam).

use bmux_color::Rgb;
use bmux_tui::component::{
    Component, ComponentRevision, Constraints, LayoutCx, LayoutId, LayoutNode, LogicalSize,
};
use bmux_tui::geometry::{Rect, Size};
use bmux_tui::paint::{LocalRect, PaintCx};
use bmux_tui::style::{Color, Style};
use bmux_tui::text::{Line, Span};
use bmux_tui_components::bar_chart::{
    BarChartComponent, BarChartItem, BarChartPolicy, BarChartStyles,
};
use bmux_tui_components::progress_bar::{
    ProgressBarComponent, ProgressBarPolicy, ProgressBarStyles, ProgressBarValue,
};
use bmux_tui_components::sparkline::{SparklineComponent, SparklinePolicy, SparklineStyles};
use bmux_tui_components::world::{Placement, Surface, SurfaceId, Vec3, World};

use super::camera::{flat, ground};
use super::font;
use crate::game::city::{City, Route};
use crate::game::math::Vec2;
use crate::game::rng::mix;

/// A board's size in cells.
pub const BOARD: Size = Size::new(32, 8);
/// The widest a board is (m).
const MAX_WIDTH: f64 = 16.0;
/// How high a board's bottom edge is above the road (m).
pub const BOARD_BASE: f64 = 6.0;
/// Boards farther than this from the camera are not drawn (m).
pub const BOARD_DISTANCE: f64 = 200.0;
/// Speed samples the speed board keeps.
pub const HISTORY: usize = 9;

/// What a board shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BoardKind {
    /// The race order.
    Standings,
    /// The player's laps.
    Laps,
    /// The player's speed.
    Speed,
    /// Free roam's clock and traffic.
    Clock,
}

/// Where a board stands.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Site {
    /// What it shows.
    pub kind: BoardKind,
    /// Where it hangs, facing the street.
    pub placement: Placement,
    /// The point racers drive toward when they face it, and their direction of travel.
    pub approach: (Vec2, Vec2),
}

/// One racer's row on the standings board.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Row {
    /// Its position.
    pub position: u32,
    /// Its name ("YOU", "R1", ...).
    pub name: String,
    /// Its car's colour.
    pub color: Rgb,
    /// Whether it is the player.
    pub player: bool,
    /// Its lap.
    pub lap: u32,
    /// Whether it has finished.
    pub finished: bool,
}

/// What every board shows this frame.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct BoardData {
    /// The race order (empty in free roam).
    pub standings: Vec<Row>,
    /// Racers in the race.
    pub racers: u32,
    /// The player's finished laps (ticks).
    pub laps: Vec<u64>,
    /// The player's best lap.
    pub best: Option<u64>,
    /// The player's speed (whole km/h).
    pub speed: u32,
    /// Recent speeds (km/h), oldest first.
    pub history: Vec<u64>,
    /// Free roam's clock (ticks driven).
    pub driven: u64,
    /// Traffic cars.
    pub traffic: usize,
    /// The high-contrast palette.
    pub high_contrast: bool,
}

/// The boards' colours.
#[derive(Debug, Clone, Copy)]
struct Colors {
    paper: Color,
    ink: Color,
    muted: Color,
    accent: Color,
    bar: Color,
    empty: Color,
}

impl Colors {
    const fn of(data: &BoardData) -> Self {
        if data.high_contrast {
            Self {
                paper: Color::Rgb(0, 0, 0),
                ink: Color::Rgb(255, 255, 255),
                muted: Color::Rgb(220, 220, 220),
                accent: Color::Rgb(255, 230, 0),
                bar: Color::Rgb(255, 230, 0),
                empty: Color::Rgb(90, 90, 90),
            }
        } else {
            Self {
                paper: Color::Rgb(12, 18, 44),
                ink: Color::Rgb(236, 240, 255),
                muted: Color::Rgb(150, 162, 200),
                accent: Color::Rgb(255, 190, 40),
                bar: Color::Rgb(90, 200, 250),
                empty: Color::Rgb(40, 52, 90),
            }
        }
    }
}

/// Where boards stand in `city`: on gantries across the road, facing the oncoming racers, a
/// little past gates spread along `route` (in free roam, on the roads nearest `start`, facing
/// alternate ways), their bottom edge [`BOARD_BASE`] above the road.
#[must_use]
pub fn sites(city: &City, route: Option<&Route>, start: Vec2) -> Vec<Site> {
    // Where each board stands and the direction of the traffic it faces.
    let spots: Vec<(Vec2, Vec2)> = route.map_or_else(
        || {
            let mut roads: Vec<(f64, usize)> = city
                .roads
                .iter()
                .enumerate()
                .map(|(index, road)| (road.start.lerp(road.end, 0.5).distance(start), index))
                .collect();
            roads.sort_by(|a, b| a.0.total_cmp(&b.0).then(a.1.cmp(&b.1)));
            roads
                .iter()
                .take(4)
                .enumerate()
                .map(|(k, &(_, index))| {
                    let road = &city.roads[index];
                    let along = (road.end - road.start).normalized();
                    let travel = if k % 2 == 0 { along } else { -along };
                    (road.start.lerp(road.end, 0.5) + travel * 10.0, travel)
                })
                .collect()
        },
        |route| {
            let straight: Vec<_> = route
                .checkpoints
                .iter()
                .filter(|gate| gate.dir_in == gate.dir_out)
                .collect();
            let count = straight.len();
            (0..4.min(count))
                .map(|k| {
                    // Spread along the route but never at the start line (straight gate
                    // 0), which has a gantry of its own: the others are 1 to count - 1.
                    let others = count.saturating_sub(1).max(1);
                    let gate = straight[(1 + (k * count / 4 + count / 8) % others).min(count - 1)];
                    let travel = gate.dir_in.vec();
                    (gate.pos + travel * 14.0, travel)
                })
                .collect()
        },
    );
    let kinds = if route.is_some() {
        [
            BoardKind::Standings,
            BoardKind::Speed,
            BoardKind::Laps,
            BoardKind::Speed,
        ]
    } else {
        [
            BoardKind::Speed,
            BoardKind::Clock,
            BoardKind::Speed,
            BoardKind::Clock,
        ]
    };
    let width = (city.road_width + 1.0).min(MAX_WIDTH);
    let column = width / f64::from(BOARD.width);
    let height = column * f64::from(BOARD.height) * 2.0;
    spots
        .into_iter()
        .zip(kinds)
        .filter_map(|((point, travel), kind)| {
            // It faces back along `travel`; its columns run to the right of a driver facing
            // it, so its text reads left to right.
            let out = flat(-travel);
            let right = Vec3::Y.cross(out);
            let placement = Placement::new(
                ground(point, height.mul_add(0.5, BOARD_BASE)),
                right,
                Vec3::Y,
                column,
            )?;
            Some(Site {
                kind,
                placement,
                approach: (point, travel),
            })
        })
        .collect()
}

/// A board's world size (width, height) in metres.
#[must_use]
pub fn board_size(site: &Site) -> (f64, f64) {
    let column = site.placement.column;
    (
        column * f64::from(BOARD.width),
        column * f64::from(BOARD.height) * 2.0,
    )
}

/// The world of boards for a frame: those of `sites` within [`BOARD_DISTANCE`] of `eye`,
/// showing `data`.
#[must_use]
pub fn world<'a>(sites: &[Site], data: &'a BoardData, eye: Vec3) -> World<'a> {
    let mut world = World::new("racer.boards");
    for (index, site) in sites.iter().enumerate() {
        if (site.placement.center - eye).length() > BOARD_DISTANCE {
            continue;
        }
        let id = SurfaceId(u64::try_from(index).unwrap_or(u64::MAX));
        world.push(Surface::component(
            id,
            site.placement,
            BOARD,
            Board {
                kind: site.kind,
                data,
                id: id.0,
            },
        ));
    }
    world
}

/// One board.
struct Board<'a> {
    kind: BoardKind,
    data: &'a BoardData,
    id: u64,
}

impl Board<'_> {
    /// A hash of what this board shows, so an unchanged board reuses its picture.
    fn content(&self) -> u64 {
        let data = self.data;
        let mut hash = mix(self.id ^ ((self.kind as u64) << 8) ^ u64::from(data.high_contrast));
        let mut feed = |value: u64| hash = mix(hash ^ value);
        match self.kind {
            BoardKind::Standings => {
                feed(u64::from(data.racers));
                for row in &data.standings {
                    feed(u64::from(row.position) << 32 | u64::from(row.lap));
                    feed(u64::from(row.finished) | u64::from(row.player) << 1);
                    feed(
                        u64::from(row.color.r) << 16
                            | u64::from(row.color.g) << 8
                            | u64::from(row.color.b),
                    );
                    for byte in row.name.bytes() {
                        feed(u64::from(byte));
                    }
                }
            }
            BoardKind::Laps => {
                for lap in &data.laps {
                    feed(*lap);
                }
                feed(data.best.unwrap_or(u64::MAX));
                feed(
                    data.standings
                        .iter()
                        .find(|row| row.player)
                        .map_or(0, |row| u64::from(row.lap)),
                );
            }
            BoardKind::Speed => {
                feed(u64::from(data.speed));
                for sample in &data.history {
                    feed(*sample);
                }
            }
            BoardKind::Clock => {
                feed(data.driven / 60);
                feed(data.traffic as u64);
            }
        }
        hash
    }

    fn paint_standings(&self, cx: &mut PaintCx<'_, '_>, colors: Colors) {
        let data = self.data;
        let player = data.standings.iter().position(|row| row.player);
        // Everything in big letters, which read from the chase camera where a table of small
        // ones did not: the position out of the field in double size, then who the player
        // chases (with that car's colour beside its name), or that the player leads.
        let headline = player
            .and_then(|index| data.standings.get(index))
            .map_or_else(
                || "P-".to_owned(),
                |row| format!("P{}/{}", row.position, data.racers),
            );
        font::paint_double(
            cx,
            1,
            0,
            BOARD.width - 1,
            &headline,
            colors.accent,
            colors.paper,
        );
        let ahead = player
            .and_then(|index| index.checked_sub(1))
            .and_then(|index| data.standings.get(index));
        match (player, ahead) {
            (Some(_), Some(row)) => {
                // "CHASE", the chased car's colour as a bar, then its name.
                let name_at = 1 + 6 * font::ADVANCE;
                font::paint(cx, 1, 5, name_at - 1, "CHASE", colors.muted, colors.paper);
                cx.fill(
                    LocalRect::new(i32::from(name_at) - 4, 5, 2, font::ROWS),
                    " ",
                    Style::new().bg(Color::Rgb(row.color.r, row.color.g, row.color.b)),
                );
                font::paint(
                    cx,
                    i32::from(name_at),
                    5,
                    BOARD.width - name_at,
                    &row.name,
                    colors.ink,
                    colors.paper,
                );
            }
            (Some(_), None) => {
                font::paint(
                    cx,
                    1,
                    5,
                    BOARD.width - 1,
                    "YOU LEAD",
                    colors.ink,
                    colors.paper,
                );
            }
            (None, _) => {}
        }
    }

    fn paint_laps(&self, cx: &mut PaintCx<'_, '_>, colors: Colors) {
        let data = self.data;
        let lap = data
            .standings
            .iter()
            .find(|row| row.player)
            .map_or(1, |row| row.lap);
        let headline = format!("L{lap}");
        font::paint_double(cx, 1, 0, 14, &headline, colors.accent, colors.paper);
        let best = data.best.map_or_else(|| "-:--.-".to_owned(), short_time);
        cx.write_line(
            LocalRect::new(16, 0, BOARD.width - 16, 1),
            &Line::from_spans([Span::styled(
                "best lap",
                Style::new().fg(colors.muted).bg(colors.paper),
            )]),
        );
        font::paint(cx, 16, 1, BOARD.width - 16, &best, colors.ink, colors.paper);
        let labels: Vec<String> = (1..=data.laps.len()).map(|lap| format!("L{lap}")).collect();
        let items: Vec<BarChartItem<'_>> = data
            .laps
            .iter()
            .zip(&labels)
            .rev()
            .take(3)
            .rev()
            .map(|(ticks, label)| BarChartItem::new(label, *ticks))
            .collect();
        let chart = BarChartComponent::new("board.laps", &items)
            .policy(BarChartPolicy {
                label_width: 3,
                ..BarChartPolicy::compact()
            })
            .styles(BarChartStyles {
                label: Style::new().fg(colors.muted).bg(colors.paper),
                bar: Style::new().fg(colors.bar).bg(colors.paper),
                empty: Style::new().fg(colors.empty).bg(colors.paper),
                value: Style::new().fg(colors.muted).bg(colors.paper),
                empty_message: Style::new().fg(colors.muted).bg(colors.paper),
            })
            .empty("no lap yet");
        cx.paint_component(&chart, Rect::new(16, 5, BOARD.width - 17, 3));
    }

    fn paint_speed(&self, cx: &mut PaintCx<'_, '_>, colors: Colors) {
        let data = self.data;
        let digits = format!("{:>3}", data.speed.min(999));
        font::paint_double(cx, 1, 0, 21, &digits, colors.accent, colors.paper);
        font::paint(cx, 22, 0, BOARD.width - 22, "KM", colors.ink, colors.paper);
        let gauge = ProgressBarComponent::new(
            "board.speed",
            ProgressBarValue::ratio(u64::from(data.speed.min(180)), 180),
        )
        .policy(ProgressBarPolicy::bare())
        .styles(ProgressBarStyles {
            filled: Style::new().fg(colors.bar).bg(colors.paper),
            empty: Style::new().fg(colors.empty).bg(colors.paper),
            label: Style::new().fg(colors.ink).bg(colors.paper),
            complete: Style::new().fg(colors.bar).bg(colors.paper),
            indeterminate: Style::new().fg(colors.bar).bg(colors.paper),
            background: Style::new().bg(colors.paper),
        });
        cx.paint_component(&gauge, Rect::new(1, 6, BOARD.width - 2, 1));
        let spark = SparklineComponent::new("board.history", &data.history)
            .policy(SparklinePolicy {
                max: Some(180),
                ..SparklinePolicy::bare()
            })
            .styles(SparklineStyles {
                normal: Style::new().fg(colors.ink).bg(colors.paper),
                latest: Style::new().fg(colors.accent).bg(colors.paper),
                ..SparklineStyles::default()
            });
        cx.paint_component(&spark, Rect::new(22, 4, BOARD.width - 23, 1));
        cx.write_line(
            LocalRect::new(1, 7, BOARD.width - 2, 1),
            &Line::from_spans([Span::styled(
                "your speed, km/h",
                Style::new().fg(colors.muted).bg(colors.paper),
            )]),
        );
    }

    fn paint_clock(&self, cx: &mut PaintCx<'_, '_>, colors: Colors) {
        let data = self.data;
        let seconds = data.driven / 60;
        let clock = format!("{}:{:02}", (seconds / 60).min(9), seconds % 60);
        font::paint_double(
            cx,
            1,
            0,
            BOARD.width - 1,
            &clock,
            colors.accent,
            colors.paper,
        );
        cx.write_line(
            LocalRect::new(1, 6, BOARD.width - 2, 1),
            &Line::from_spans([Span::styled(
                format!("free roam  {} cars about", data.traffic),
                Style::new().fg(colors.muted).bg(colors.paper),
            )]),
        );
    }
}

/// A lap time short enough for the big font: `m:ss.c`.
fn short_time(ticks: u64) -> String {
    let tenths = ticks * 10 / 60;
    format!("{}:{:02}.{}", tenths / 600, tenths / 10 % 60, tenths % 10)
}

impl Component for Board<'_> {
    fn layout(&self, constraints: Constraints, _cx: &mut LayoutCx) -> LayoutNode {
        LayoutNode::leaf(
            LayoutId::new(format!("board.{}", self.id)),
            constraints.constrain(LogicalSize::terminal(BOARD)),
        )
    }

    fn paint(&self, _layout: &LayoutNode, cx: &mut PaintCx<'_, '_>) {
        let colors = Colors::of(self.data);
        cx.fill(
            LocalRect::new(0, 0, BOARD.width, BOARD.height),
            " ",
            Style::new().bg(colors.paper),
        );
        match self.kind {
            BoardKind::Standings => self.paint_standings(cx, colors),
            BoardKind::Laps => self.paint_laps(cx, colors),
            BoardKind::Speed => self.paint_speed(cx, colors),
            BoardKind::Clock => self.paint_clock(cx, colors),
        }
    }

    fn revision(&self) -> ComponentRevision {
        ComponentRevision::new(self.id, self.content())
    }
}
