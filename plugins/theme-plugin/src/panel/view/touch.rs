//! What an effect does to a small window on a card, as well as cells can say it. The window
//! around the panel shows how it really looks; here the cards only have to differ.

use bmux_color::{Rgb, darken, desaturate, mix};
use bmux_plugin::{ExtensionRect as Rect, RenderCell, RenderColor};
use bmux_plugin_ui_kit::{Paint, paint};
use bmux_shaders_plugin_api::shaders_watch_v1::Look;

const RED: Rgb = Rgb::new(255, 64, 72);
const CYAN: Rgb = Rgb::new(48, 208, 255);
const WARM: Rgb = Rgb::new(255, 190, 90);

/// Where a cell is on its card.
struct Place {
    x: u16,
    y: u16,
    w: u16,
    h: u16,
}

impl Place {
    /// From -1 at the left to 1 at the right, and from the top to the bottom.
    fn off_center(&self) -> (f64, f64) {
        let part = |at: u16, all: u16| {
            let last = f64::from(all.saturating_sub(1).max(1));
            f64::from(at).mul_add(2.0, -last) / last
        };
        (part(self.x, self.w), part(self.y, self.h))
    }

    /// 0 in the middle and 1 in a corner.
    fn to_corner(&self) -> f64 {
        let (x, y) = self.off_center();
        (x * x * y * y).sqrt()
    }

    /// 1 at an edge, 0 a few cells inside.
    fn to_edge(&self) -> f64 {
        let near = |at: u16, all: u16| at.min(all.saturating_sub(1).saturating_sub(at));
        // Cells are twice as high as they are wide.
        let cells = near(self.x, self.w).min(near(self.y, self.h).saturating_mul(2));
        (1.0 - f64::from(cells) / 5.0).max(0.0)
    }

    /// The same from 0 to 1 for a place each time, without a pattern to see.
    fn chance(&self) -> f64 {
        let mut seed = u32::from(self.x).wrapping_mul(0x9E37_79B1)
            ^ u32::from(self.y).wrapping_mul(0x85EB_CA77);
        seed = (seed ^ (seed >> 15)).wrapping_mul(0x2C1B_3C6D);
        f64::from((seed ^ (seed >> 12)) & 0xFF) / 255.0
    }
}

/// The glyph's color and the one behind it.
type Colors = (Rgb, Rgb);

/// Change `area` as `look` would. A shader that is not known here leaves it as it is.
pub fn touch(out: &mut Paint, area: Rect, look: &Look) {
    let change: fn(&Place, char, Colors) -> (char, Colors) = match look.shader.as_str() {
        "bell-flash" => {
            |place, glyph, (fg, bg)| (glyph, (mix(WARM, fg, place.to_edge()), mix(WARM, bg, 0.09)))
        }
        "bloom" => {
            |_, glyph, (fg, bg)| (glyph, (mix(Rgb::WHITE, fg, 0.4), mix(Rgb::WHITE, bg, 0.07)))
        }
        "chromatic" => |place, glyph, (fg, bg)| {
            let (x, _) = place.off_center();
            let edge = if x < 0.0 { RED } else { CYAN };
            (glyph, (mix(edge, fg, x.abs().min(1.0) * 0.85), bg))
        },
        "color-vision" => |_, glyph, (fg, bg)| (glyph, (apart(fg), apart(bg))),
        "crt" => |place, glyph, (fg, bg)| {
            let line = if place.y % 2 == 0 { 1.0 } else { 0.78 };
            // The tube is never quite dark.
            (
                glyph,
                (mix(fg, Rgb::BLACK, line), mix(Rgb::WHITE, bg, 0.05)),
            )
        },
        "cursor-trail" => |place, glyph, (fg, bg)| {
            // The cursor is on the last line of the pane on the left, behind its prompt.
            let behind = place.x.checked_sub(5).filter(|far| *far < 10);
            let Some(far) = behind.filter(|_| place.y + 2 == place.h) else {
                return (glyph, (fg, bg));
            };
            let light = 0.7 * (1.0 - f64::from(far) / 10.0);
            (glyph, (fg, mix(Rgb::WHITE, bg, light)))
        },
        "film-grain" => |place, glyph, (fg, bg)| {
            let grain = place.chance();
            let fg = darken(fg, grain * 0.35);
            (glyph, (fg, mix(Rgb::WHITE, bg, grain * 0.12)))
        },
        "focus-dim" => |place, glyph, (fg, bg)| {
            // The pane without the focus is on the right, below the bar.
            if place.y == 0 || place.x < place.w * 3 / 5 {
                return (glyph, (fg, bg));
            }
            let dim = |color| darken(desaturate(color, 0.15), 0.28);
            (glyph, (dim(fg), dim(bg)))
        },
        "pixelate" => |place, glyph, (fg, bg)| {
            const BLOCKS: [char; 6] = ['▀', '▄', '▌', '▐', '▚', '▞'];
            if glyph.is_alphanumeric() {
                let at = usize::from(place.x * 5 + place.y * 3) % BLOCKS.len();
                return (BLOCKS[at], (mix(fg, bg, 0.85), bg));
            }
            (glyph, (fg, bg))
        },
        "scanlines" => |place, glyph, (fg, bg)| {
            let dark = if place.y % 2 == 0 { 0.0 } else { 0.55 };
            (glyph, (mix(Rgb::BLACK, fg, dark), bg))
        },
        "vignette" => |place, glyph, (fg, bg)| {
            let dark = (1.2 * place.to_corner()).min(0.85);
            (glyph, (mix(Rgb::BLACK, fg, dark), bg))
        },
        _ => return,
    };
    out.repaint(area, |x, y, cell| {
        let (w, h) = (area.w, area.h);
        if let (Some(glyph), Some(colors)) = (cell.ch, colors(cell)) {
            let (glyph, (fg, bg)) = change(&Place { x, y, w, h }, glyph, colors);
            cell.ch = Some(glyph);
            cell.style = cell.style.foreground(paint(fg)).background(paint(bg));
        }
    });
}

fn colors(cell: &RenderCell) -> Option<Colors> {
    let rgb = |color| match color {
        Some(RenderColor::Rgb { r, g, b }) => Some(Rgb::new(r, g, b)),
        _ => None,
    };
    rgb(cell.style.fg).zip(rgb(cell.style.bg))
}

/// Red and green moved to orange and blue, which more people can tell apart. Grays stay.
fn apart(color: Rgb) -> Rgb {
    let [red, green, blue] = color.to_unit();
    let greener = green - red;
    if greener > 0.0 {
        let green = greener.mul_add(-0.25, green);
        Rgb::from_unit([red, green, greener.mul_add(0.8, blue).min(1.0)])
    } else {
        let green = greener.mul_add(-0.45, green);
        Rgb::from_unit([red, green, greener.mul_add(0.4, blue).max(0.0)])
    }
}

#[cfg(test)]
mod tests {
    use bmux_plugin_ui_kit::on;

    use super::*;

    /// A card's cells after an effect changed them.
    fn after(shader: &str) -> Vec<(Option<char>, Option<Colors>)> {
        let mut out = Paint::new();
        let area = Rect::new(0, 0, 20, 6);
        out.fill(area, Rgb::new(20, 20, 30));
        out.text(
            2,
            2,
            "words",
            on(Rgb::new(40, 220, 90), Rgb::new(20, 20, 30)),
        );
        let look = Look {
            shader: shader.to_owned(),
            preset: None,
            about: String::new(),
            targets: Vec::new(),
            moving: false,
            tint: String::new(),
        };
        touch(&mut out, area, &look);
        let mut cells = Vec::new();
        out.repaint(area, |_, _, cell| cells.push((cell.ch, colors(cell))));
        cells
    }

    #[test]
    fn known_effects_change_a_card_each_in_its_own_way() {
        let known = [
            "bell-flash",
            "bloom",
            "chromatic",
            "color-vision",
            "crt",
            "cursor-trail",
            "film-grain",
            "focus-dim",
            "pixelate",
            "scanlines",
            "vignette",
        ];
        let plain = after("somebody's own");
        assert_eq!(plain[2 * 20 + 2].0, Some('w'));
        let mut seen = vec![plain];
        for shader in known {
            let cells = after(shader);
            assert!(!seen.contains(&cells), "{shader}");
            seen.push(cells);
        }
    }
}
