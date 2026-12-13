//! Frames as colour images, to look at what the racer draws: each cell becomes a block of
//! 6 × 12 pixels (half blocks, eighths and shades exactly, letters and digits in the racer's
//! 3 × 5 font, other glyphs as a tint of their ink), written as an uncompressed PNG.

use std::path::Path;

use bmux_color::Rgb;
use bmux_tui::buffer::Buffer;
use bmux_tui::style::{Color, Modifier};

use crate::racer::font;

const CELL_W: usize = 6;
const CELL_H: usize = 12;

fn rgb(color: Option<Color>, default: Rgb) -> Rgb {
    color.and_then(Color::approximate_rgb).unwrap_or(default)
}

fn blend(a: Rgb, b: Rgb, t: f64) -> Rgb {
    let channel = |a: u8, b: u8| {
        let value = (f64::from(b) - f64::from(a)).mul_add(t, f64::from(a));
        // Rounded into 0..=255.
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let byte = value.round().clamp(0.0, 255.0) as u8;
        byte
    };
    Rgb::new(channel(a.r, b.r), channel(a.g, b.g), channel(a.b, b.b))
}

/// Whether pixel `(x, y)` of a cell (6 × 12) is inked by `symbol`, or how much of it (a shade).
fn ink(symbol: &str, x: usize, y: usize) -> f64 {
    let eighth = |count: usize, vertical: bool| {
        let filled = if vertical {
            y >= CELL_H - CELL_H * count / 8
        } else {
            x < CELL_W * count / 8
        };
        f64::from(u8::from(filled))
    };
    match symbol {
        " " | "" => 0.0,
        "▀" => f64::from(u8::from(y < CELL_H / 2)),
        "▄" => f64::from(u8::from(y >= CELL_H / 2)),
        "█" => 1.0,
        "▐" => f64::from(u8::from(x >= CELL_W / 2)),
        "▌" => f64::from(u8::from(x < CELL_W / 2)),
        "░" => 0.25,
        "▒" => 0.5,
        "▓" => 0.75,
        "▁" => eighth(1, true),
        "▂" => eighth(2, true),
        "▃" => eighth(3, true),
        "▅" => eighth(5, true),
        "▆" => eighth(6, true),
        "▇" => eighth(7, true),
        "▏" => eighth(1, false),
        "▎" => eighth(2, false),
        "▍" => eighth(3, false),
        "▋" => eighth(5, false),
        "▊" => eighth(6, false),
        "▉" => eighth(7, false),
        other => {
            let mut chars = other.chars();
            match (chars.next(), chars.next()) {
                (Some(c), None) if font::glyph(c).is_some() => {
                    // The 3 × 5 glyph doubled, one pixel row down.
                    let (gx, gy) = (x / 2, y.wrapping_sub(1) / 2);
                    let (Ok(gx), Ok(gy)) = (u16::try_from(gx), u16::try_from(gy)) else {
                        return 0.0;
                    };
                    f64::from(u8::from(y >= 1 && font::inked(c, gx, gy)))
                }
                _ => 0.35,
            }
        }
    }
}

/// The frame in `buffer` as RGB pixels, `CELL_W × CELL_H` per cell.
fn pixels(buffer: &Buffer) -> (usize, usize, Vec<u8>) {
    let area = buffer.area();
    let (width, height) = (
        usize::from(area.width) * CELL_W,
        usize::from(area.height) * CELL_H,
    );
    let mut out = vec![0_u8; width * height * 3];
    for row in 0..area.height {
        for column in 0..area.width {
            let Some(cell) = buffer.get(bmux_tui::geometry::Point::new(
                area.x + column,
                area.y + row,
            )) else {
                continue;
            };
            let style = cell.style;
            let mut fg = rgb(style.fg, Rgb::new(220, 220, 220));
            let mut bg = rgb(style.bg, Rgb::new(0, 0, 0));
            if style.modifiers.contains(Modifier::REVERSED) {
                std::mem::swap(&mut fg, &mut bg);
            }
            let symbol: &str = &cell.symbol;
            for y in 0..CELL_H {
                for x in 0..CELL_W {
                    let color = blend(bg, fg, ink(symbol, x, y));
                    let px = usize::from(column) * CELL_W + x;
                    let py = usize::from(row) * CELL_H + y;
                    let index = (py * width + px) * 3;
                    out[index] = color.r;
                    out[index + 1] = color.g;
                    out[index + 2] = color.b;
                }
            }
        }
    }
    (width, height, out)
}

/// Draw `buffer`'s cells in `rects` over `rgb` (`width` pixels a row) at `cell` pixels a
/// cell, as a presenter shows cells where an image is occluded.
pub fn paint_cells_over(
    rgb: &mut [u8],
    width: usize,
    buffer: &Buffer,
    rects: &[bmux_tui::geometry::Rect],
    cell: [usize; 2],
) {
    for rect in rects {
        for row in rect.y..rect.bottom() {
            for column in rect.x..rect.right() {
                let Some(found) = buffer.get(bmux_tui::geometry::Point::new(column, row)) else {
                    continue;
                };
                let style = found.style;
                let mut fg = rgb_of(style.fg, Rgb::new(220, 220, 220));
                let mut bg = rgb_of(style.bg, Rgb::new(0, 0, 0));
                if style.modifiers.contains(Modifier::REVERSED) {
                    std::mem::swap(&mut fg, &mut bg);
                }
                for y in 0..cell[1] {
                    for x in 0..cell[0] {
                        let amount = ink(&found.symbol, x * CELL_W / cell[0], y * CELL_H / cell[1]);
                        let color = blend(bg, fg, amount);
                        let px = usize::from(column) * cell[0] + x;
                        let py = usize::from(row) * cell[1] + y;
                        let index = (py * width + px) * 3;
                        if let Some(out) = rgb.get_mut(index..index + 3) {
                            out.copy_from_slice(&[color.r, color.g, color.b]);
                        }
                    }
                }
            }
        }
    }
}

fn rgb_of(color: Option<Color>, default: Rgb) -> Rgb {
    rgb(color, default)
}

fn crc32(bytes: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFF_u32;
    for &byte in bytes {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            crc = if crc & 1 == 1 {
                (crc >> 1) ^ 0xEDB8_8320
            } else {
                crc >> 1
            };
        }
    }
    !crc
}

fn chunk(out: &mut Vec<u8>, kind: [u8; 4], data: &[u8]) {
    out.extend_from_slice(&u32::try_from(data.len()).expect("small").to_be_bytes());
    let start = out.len();
    out.extend_from_slice(&kind);
    out.extend_from_slice(data);
    let crc = crc32(&out[start..]);
    out.extend_from_slice(&crc.to_be_bytes());
}

/// Write `buffer` to `path` as a PNG (stored, uncompressed deflate blocks).
pub fn write_png(buffer: &Buffer, path: &Path) {
    let (width, height, rgb) = pixels(buffer);
    write_rgb_png(width, height, &rgb, path);
}

/// Write `rgb` (three bytes a pixel, `width` × `height`, rows top to bottom) to `path` as a
/// PNG.
pub fn write_rgb_png(width: usize, height: usize, rgb: &[u8], path: &Path) {
    let mut raw = Vec::with_capacity((width * 3 + 1) * height);
    for row in rgb.chunks(width * 3) {
        raw.push(0);
        raw.extend_from_slice(row);
    }
    let mut zlib = vec![0x78, 0x01];
    let blocks: Vec<&[u8]> = raw.chunks(65_535).collect();
    for (index, block) in blocks.iter().enumerate() {
        zlib.push(u8::from(index + 1 == blocks.len()));
        let len = u16::try_from(block.len()).expect("a block");
        zlib.extend_from_slice(&len.to_le_bytes());
        zlib.extend_from_slice(&(!len).to_le_bytes());
        zlib.extend_from_slice(block);
    }
    let (mut a, mut b) = (1_u32, 0_u32);
    for &byte in &raw {
        a = (a + u32::from(byte)) % 65_521;
        b = (b + a) % 65_521;
    }
    zlib.extend_from_slice(&((b << 16) | a).to_be_bytes());
    let mut png = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
    let mut header = Vec::new();
    header.extend_from_slice(&u32::try_from(width).expect("small").to_be_bytes());
    header.extend_from_slice(&u32::try_from(height).expect("small").to_be_bytes());
    header.extend_from_slice(&[8, 2, 0, 0, 0]);
    chunk(&mut png, *b"IHDR", &header);
    chunk(&mut png, *b"IDAT", &zlib);
    chunk(&mut png, *b"IEND", &[]);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).expect("the image directory");
    }
    std::fs::write(path, png).expect("the image");
}
