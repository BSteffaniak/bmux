//! Parity of the composed plane paint with bdag's asset graph canvas.
//!
//! `tests/plane_fixtures/drawing.json` was recorded by a throwaway program
//! (`/private/tmp/plane-drawing/oracle`) running bdag's canvas pass copied verbatim from bdag
//! commit `b93547ebc6c7252857d9c7910065fa67a8e35fdd` (`packages/app/src/view/graph.rs`: the
//! layered passes of `render`, `Scene`, `Role`, the `Braille` canvas, `edge_ink`, `draw_edges`,
//! `draw_dot`, `draw_arrowheads`, `node_pointer`, `draw_card`, `draw_pill`, `draw_labels`,
//! `Occupancy`, `location_hue`, `draw_regions`, `draw_region_labels`, `draw_minimap` and
//! `draw_zoom`, with bdag's `pointer::grab`/`action` and `ui` helpers). Its only stand-ins:
//! a node's status colour is `status_rgb` of a random status (bdag reads it from the asset), a
//! card's interior is a small deterministic card (bdag's `card_lines` reads asset data and
//! stays in bdag; [`card_lines`] below is the same stand-in), the zoom slider's `ln` is libm's
//! `log` (as BMUX's), and the chips bdag draws over the canvas afterwards are left out.
//!
//! Each scene is a random graph arranged by `bmux_arrange` with code locations and groups as
//! two-level zones (some folded), random statuses, selection, hover, marks and tracing, at a
//! zoom around one of the detail thresholds (points, pills, cards, point labels, inner zones and
//! their fade, outer zone labels) or anywhere in the range, over a canvas narrow or wide, painted
//! over a patterned background. The fixture records what bdag computed for each item (its role,
//! hover, fade, fold, tone and labels) and connector (its ink) — what a migrating caller passes —
//! and what bdag painted: every cell (symbol and style; the first 24 scenes in full, the rest as
//! FNV-1a digests of the snapshot), every hit region (area, role and pointer) and the minimap
//! rectangle. The plane must reproduce all of it exactly, but for one deliberate difference: a
//! hovered pill widened to its whole name registers its hit region over the widened cells
//! (bdag's canvas, at that commit, over its box only; bdag has since done the same), so the
//! comparison maps that one region back to the pill's box ([`bdag_pill_hit`]).
//!
//! Regenerate with `plane-drawing-oracle drawing.json 200 24` (200 scenes, the first 24 in full).

use std::borrow::Cow;

use bmux_tui::buffer::Buffer;
use bmux_tui::chrome::BorderSet;
use bmux_tui::frame::Frame;
use bmux_tui::geometry::Rect;
use bmux_tui::hit::HitRegion;
use bmux_tui::paint::PaintCx;
use bmux_tui::snapshot::buffer_snapshot;
use bmux_tui::style::{Color, Modifier, Style};
use bmux_tui::text::{Line, Span};
use bmux_tui::text_width::display_width;
use bmux_tui_components::plane::connectors::{Connector, ConnectorInk, ItemBounds};
use bmux_tui_components::plane::{
    CardInterior, DetailLevel, ExpandedItem, ItemEmphasis, ItemId, ItemRole, OverviewStyles, Plane,
    PlaneCamera, PlaneCues, PlaneIndex, PlaneItem, PlaneItems, PlaneOptions, PlanePalette,
    PlaneState, PlaneStyles, WorldBounds, WorldRect, Zone, ZoneConfig, ZoomControlStyles, blend,
};
use serde_json::Value;

fn fixture() -> Value {
    let path = format!(
        "{}/tests/plane_fixtures/drawing.json",
        env!("CARGO_MANIFEST_DIR")
    );
    let text = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{path}: {e}"));
    serde_json::from_str(&text).expect("fixture JSON")
}

/// Floats are Rust's shortest round-trip decimals, as strings (parsed back exactly).
fn float(v: &Value) -> f64 {
    v.as_str().expect("float").parse().expect("float")
}

fn small(v: &Value) -> u16 {
    u16::try_from(v.as_u64().expect("unsigned")).expect("u16")
}

fn count(v: &Value) -> usize {
    usize::try_from(v.as_u64().expect("unsigned")).expect("usize")
}

fn rgb(v: &Value) -> Color {
    let hex = v.as_str().expect("colour");
    let channel = |k: usize| u8::from_str_radix(&hex[k..k + 2], 16).expect("hex colour");
    Color::Rgb(channel(0), channel(2), channel(4))
}

fn text(v: &Value) -> &str {
    v.as_str().expect("string")
}

fn role(v: &Value) -> ItemRole {
    match text(v) {
        "selected" => ItemRole::Selected,
        "hovered" => ItemRole::Hovered,
        "marked" => ItemRole::Marked,
        "upstream" => ItemRole::Upstream,
        "downstream" => ItemRole::Downstream,
        _ => ItemRole::Other,
    }
}

/// bdag's theme colours, as the plane's styles (what bdag passes when it migrates).
struct Theme<'a>(&'a Value);

impl Theme<'_> {
    fn get(&self, key: &str) -> Color {
        rgb(&self.0[key])
    }

    fn styles(&self) -> PlaneStyles {
        let t = |key: &str| self.get(key);
        let canvas = t("surface");
        let fg = |c: Color| Style::new().fg(c);
        let on_canvas = |c: Color| Style::new().fg(c).bg(canvas);
        let bg = t("bg");
        PlaneStyles {
            palette: PlanePalette {
                canvas,
                surface: t("raised"),
                text: t("text"),
                muted: t("muted"),
                border: t("border"),
                on_selected: bg,
                selected: t("accent"),
                marked: t("special"),
                upstream: t("accent"),
                downstream: t("accent2"),
                zone_hues: [
                    t("accent"),
                    t("accent2"),
                    t("info"),
                    t("special"),
                    t("success"),
                    t("warning"),
                ],
                fade: 0.7,
                cues: PlaneCues::DEFAULT,
            },
            overview: OverviewStyles {
                background: Style::new().bg(bg),
                border: Style::new().fg(t("border")).bg(bg),
                border_set: BorderSet::ROUNDED,
                item: fg(blend(t("muted"), bg, 0.2)),
                related: fg(blend(t("text"), t("accent"), 0.4)),
                marked: fg(t("special")),
                selected: fg(t("accent")),
                viewport: fg(t("accent2")),
            },
            zoom_control: ZoomControlStyles {
                buttons: on_canvas(t("muted")),
                filled: on_canvas(blend(t("accent"), t("border"), 0.35)),
                knob: on_canvas(t("accent")),
                marker: on_canvas(t("border")),
                track: on_canvas(t("border")),
                label: on_canvas(t("text")),
            },
        }
    }
}

/// The scene's items: bdag's nodes by layout position, `ItemId(position)`.
struct Items<'a> {
    items: Vec<PlaneItem<'a>>,
    palette: PlanePalette,
    success: Color,
}

impl PlaneItems for Items<'_> {
    fn item(&self, id: ItemId) -> Option<PlaneItem<'_>> {
        let index = usize::try_from(id.0).ok()?;
        self.items.get(index).cloned()
    }

    fn card_lines(&self, id: ItemId, interior: &CardInterior) -> Vec<Line> {
        let item = &self.items[usize::try_from(id.0).expect("index")];
        card_lines(item, interior, &self.palette, self.success)
    }
}

/// The oracle's stand-in for bdag's card content: a mark and the bold name, then `i % 4` muted
/// detail rows.
fn card_lines(
    item: &PlaneItem<'_>,
    interior: &CardInterior,
    palette: &PlanePalette,
    success: Color,
) -> Vec<Line> {
    let faded = interior.emphasis.faded;
    let ink = |c: Color| {
        Style::new()
            .fg(palette.fade(c, faded))
            .bg(interior.background)
    };
    let width = usize::from(interior.width);
    let name_w = width.saturating_sub(2);
    let i = item.id.0;
    let mut lines = vec![Line::from_spans(vec![
        Span::styled("● ", ink(success)),
        Span::styled(
            pad(&ellipsize(item.name(), name_w), name_w),
            ink(palette.text).add_modifier(Modifier::BOLD),
        ),
    ])];
    for r in 0..i % 4 {
        lines.push(Line::from_spans(vec![Span::styled(
            ellipsize(&format!("detail {i}.{r} of this item"), width),
            ink(palette.muted),
        )]));
    }
    lines
}

/// bdag's `ui::ellipsize`.
fn ellipsize(text: &str, width: usize) -> String {
    if display_width(text) <= width {
        return text.to_owned();
    }
    if width == 0 {
        return String::new();
    }
    let mut out = String::new();
    let mut used = 0;
    for c in text.chars() {
        let w = display_width(c.encode_utf8(&mut [0_u8; 4]));
        if used + w > width - 1 {
            break;
        }
        used += w;
        out.push(c);
    }
    out.push('…');
    out
}

/// bdag's `ui::pad`.
fn pad(text: &str, width: usize) -> String {
    let cut = ellipsize(text, width);
    let fill = width.saturating_sub(display_width(&cut));
    format!("{cut}{}", " ".repeat(fill))
}

/// The oracle's background: the panel colour with a sparse pattern of dots.
fn background(cx: &mut PaintCx<'_, '_>, area: Rect, surface: Color, muted: Color) {
    for y in 0..area.height {
        for x in 0..area.width {
            let (symbol, style) = if (u32::from(x) * 7 + u32::from(y) * 3) % 11 == 0 {
                ("·", Style::new().fg(muted).bg(surface))
            } else {
                (" ", Style::new().bg(surface))
            };
            cx.set_cell(i32::from(x), i64::from(y), symbol, style);
        }
    }
}

fn fnv1a64(text: &str) -> String {
    let mut hash = 0xcbf2_9ce4_8422_2325_u64;
    for byte in text.bytes() {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{hash:016x}")
}

/// The area bdag's canvas (at the fixture's commit) registered for hit region `region`: a
/// hovered pill drawn widened registers over its widened cells, where bdag registered its box
/// (clipped to the canvas); every other region is as bdag registered it.
fn bdag_pill_hit(
    items: &[PlaneItem<'_>],
    state: &PlaneState,
    expanded: &[ExpandedItem],
    region: &HitRegion,
) -> Rect {
    let widened = expanded
        .iter()
        .find(|e| e.rect == region.area && region.id.as_str() == format!("plane.item.{}", e.id.0));
    let Some(item) = widened.and_then(|e| items.iter().find(|item| item.id == e.id)) else {
        return region.area;
    };
    let n = item.rect;
    let level = state
        .config
        .detail
        .level(n.width, n.height, state.camera().zoom);
    // bdag registered a widened card (clipped to one row or not) over its widened cells too;
    // only a pill (an item at label detail) differs.
    if !item.emphasis.hovered || level != DetailLevel::Label {
        return region.area;
    }
    let (sx, sy) = state.to_screen(n.x, n.y + n.height / 2.0);
    let (ex, _) = state.to_screen(n.x + n.width, n.y);
    // Screen coordinates of a fixture's pills are small.
    #[allow(clippy::cast_possible_truncation)]
    let (x0, x1, y) = (
        (sx + 0.5).floor() as i64,
        (ex + 0.5).floor() as i64,
        sy.floor() as i64,
    );
    let (x1, view) = (x0 + (x1 - x0).max(1), state.viewport());
    let (left, right) = (x0.max(i64::from(view.x)), x1.min(i64::from(view.right())));
    match (
        u16::try_from(left),
        u16::try_from(y),
        u16::try_from(right - left),
    ) {
        (Ok(x), Ok(y), Ok(width)) if width > 0 => Rect::new(x, y, width, 1),
        _ => region.area,
    }
}

/// Paint one scene with the plane; returns the cell snapshot, the hits and the overview rect.
fn paint(scene: &Value) -> (String, Vec<String>, Option<Rect>) {
    let theme = Theme(&scene["theme"]);
    let styles = theme.styles();
    let (w, h) = (float(&scene["node_size"][0]), float(&scene["node_size"][1]));
    let nodes = scene["nodes"].as_array().expect("nodes");
    // [x, y, label, expanded (when hovered), point label (when not the label), role, hovered,
    //  faded, folded, tone_border, tone, degree]
    let rects: Vec<WorldRect> = nodes
        .iter()
        .map(|n| WorldRect::new(float(&n[0]), float(&n[1]), w, h))
        .collect();
    let items: Vec<PlaneItem<'_>> = nodes
        .iter()
        .zip(&rects)
        .enumerate()
        .map(|(i, (n, rect))| {
            let id = ItemId(u64::try_from(i).expect("u64"));
            let mut item = PlaneItem::new(id, *rect, Cow::Borrowed(text(&n[2])));
            item.expanded_label = n[3].as_str().map(Cow::Borrowed);
            item.point_label = n[4].as_str().map(Cow::Borrowed);
            item.tone = rgb(&n[10]);
            item.degree = count(&n[11]);
            item.emphasis = ItemEmphasis {
                role: role(&n[5]),
                hovered: n[6].as_bool().expect("bool"),
                faded: n[7].as_bool().expect("bool"),
                folded: n[8].as_bool().expect("bool"),
                tone_border: n[9].as_bool().expect("bool"),
            };
            item
        })
        .collect();
    let index = PlaneIndex::from_items(items.iter().map(|item| (item.id, item.rect)));
    // [from, to, priority, rgb, x0, y0, x1, y1, ...]
    let edges = scene["edges"].as_array().expect("edges");
    let routes: Vec<Vec<(f64, f64)>> = edges
        .iter()
        .map(|e| {
            e.as_array().expect("edge")[4..]
                .as_chunks::<2>()
                .0
                .iter()
                .map(|p| (float(&p[0]), float(&p[1])))
                .collect()
        })
        .collect();
    let bounds = |i: usize| {
        let r = rects[i];
        ItemBounds::new(r.x, r.y, r.width, r.height)
    };
    let connectors: Vec<Connector<'_>> = edges
        .iter()
        .zip(&routes)
        .map(|(e, points)| {
            let color = rgb(&e[3]);
            let Color::Rgb(r, g, b) = color else {
                unreachable!()
            };
            Connector::new(
                points,
                bounds(count(&e[0])),
                bounds(count(&e[1])),
                ConnectorInk::new(
                    u8::try_from(count(&e[2])).expect("u8"),
                    bmux_color::Rgb::new(r, g, b),
                ),
            )
        })
        .collect();
    // [depth, outer, name, count, min_x, min_y, max_x, max_y, ...]
    let zones: Vec<Zone<'_>> = scene["zones"]
        .as_array()
        .expect("zones")
        .iter()
        .map(|z| {
            Zone::new(
                count(&z[0]),
                count(&z[1]),
                text(&z[2]),
                z.as_array().expect("zone")[4..]
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .map(|s| {
                        WorldBounds::new(float(&s[0]), float(&s[1]), float(&s[2]), float(&s[3]))
                    })
                    .collect(),
                count(&z[3]),
            )
        })
        .collect();
    let b = &scene["bounds"];
    let world = WorldBounds::new(float(&b[0]), float(&b[1]), float(&b[2]), float(&b[3]));
    let c = &scene["canvas"];
    let canvas = Rect::new(small(&c[0]), small(&c[1]), small(&c[2]), small(&c[3]));
    let mut state = PlaneState::default();
    state.set_viewport(canvas);
    let cam = &scene["camera"];
    state.set_camera(PlaneCamera::new(
        float(&cam[0]),
        float(&cam[1]),
        float(&cam[2]),
    ));
    let source = Items {
        items,
        palette: styles.palette,
        success: theme.get("success"),
    };
    let options = PlaneOptions {
        zones: ZoneConfig {
            bridge_gap: float(&scene["layer_gap"]),
            ..ZoneConfig::DEFAULT
        },
        ..PlaneOptions::DEFAULT
    };
    let plane = Plane::new(&source, &index, styles)
        .connectors(&connectors)
        .zones(&zones)
        .options(options)
        .bounds(world)
        .dragging(scene["dragging"].as_bool().expect("bool"))
        .grabbing(scene["grabbing"].as_bool().expect("bool"));
    let size = &scene["buffer"];
    let area = Rect::new(0, 0, small(&size[0]), small(&size[1]));
    let mut buffer = Buffer::empty(area);
    let (hits, overview) = {
        let mut frame = Frame::new(&mut buffer);
        let painted = {
            let mut cx = PaintCx::new(&mut frame);
            background(&mut cx, area, theme.get("surface"), theme.get("muted"));
            plane.paint(&mut cx, &mut state, canvas)
        };
        let hits = frame
            .hits()
            .regions()
            .iter()
            .map(|r| {
                let area = bdag_pill_hit(&source.items, &state, &painted.expanded, r);
                format!(
                    "{} {} {} {} {:?} {:?}",
                    area.x, area.y, area.width, area.height, r.role, r.pointer_intent
                )
            })
            .collect();
        (hits, painted.overview.map(|o| o.rect()))
    };
    (buffer_snapshot(&buffer), hits, overview)
}

#[test]
fn plane_paint_matches_bdag_canvas() {
    let doc = fixture();
    assert_eq!(
        doc["bdag_commit"],
        "b93547ebc6c7252857d9c7910065fa67a8e35fdd"
    );
    let scenes = doc["scenes"].as_array().expect("scenes");
    assert!(scenes.len() >= 100, "fixture has {} scenes", scenes.len());
    let mut failures = Vec::new();
    for scene in scenes {
        let name = text(&scene["name"]);
        let (cells, hits, overview) = paint(scene);
        if let Some(expected) = scene["expect_cells"].as_str() {
            if cells != expected {
                failures.push(format!(
                    "{name}: cells differ\n--- bdag\n{expected}\n--- plane\n{cells}"
                ));
            }
        } else if fnv1a64(&cells) != text(&scene["expect_cells_fnv1a64"]) {
            failures.push(format!("{name}: cell digest differs\n--- plane\n{cells}"));
        }
        let expected_hits: Vec<String> = scene["expect_hits"]
            .as_array()
            .expect("hits")
            .iter()
            .map(|h| {
                format!(
                    "{} {} {} {} {} {}",
                    h[0],
                    h[1],
                    h[2],
                    h[3],
                    text(&h[4]),
                    text(&h[5])
                )
            })
            .collect();
        if hits != expected_hits {
            failures.push(format!(
                "{name}: hits differ\n--- bdag\n{expected_hits:#?}\n--- plane\n{hits:#?}"
            ));
        }
        let expected_overview = scene["expect_minimap"]
            .as_array()
            .map(|r| Rect::new(small(&r[0]), small(&r[1]), small(&r[2]), small(&r[3])));
        if overview != expected_overview {
            failures.push(format!(
                "{name}: overview {overview:?}, bdag {expected_overview:?}"
            ));
        }
    }
    assert!(
        failures.is_empty(),
        "{} of {} scenes differ:\n{}",
        failures.len(),
        scenes.len(),
        failures.first().map_or("", String::as_str)
    );
}
