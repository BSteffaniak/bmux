//! Render text to a PNG for visual inspection: `render FONT TEXT OUT.png [PX] [SCRIPT]`.
//! Colour glyphs (COLR) render in colour; others in black on white.

use bmux_fonts::Face;
use bmux_fonts::shape::{Script, shape};

fn crc32(data: &[u8]) -> u32 {
    let mut crc = 0xffff_ffffu32;
    for &b in data {
        crc ^= u32::from(b);
        for _ in 0..8 {
            crc = if crc & 1 != 0 {
                (crc >> 1) ^ 0xedb8_8320
            } else {
                crc >> 1
            };
        }
    }
    !crc
}

fn png(width: usize, height: usize, rgba: &[u8]) -> Vec<u8> {
    let mut raw = Vec::new();
    for row in rgba.chunks(width * 4) {
        raw.push(0);
        raw.extend_from_slice(row);
    }
    // zlib with stored blocks.
    let mut z = vec![0x78, 0x01];
    for (i, chunk) in raw.chunks(65_535).enumerate() {
        let last = (i + 1) * 65_535 >= raw.len();
        z.push(u8::from(last));
        let len = u16::try_from(chunk.len()).unwrap();
        z.extend_from_slice(&len.to_le_bytes());
        z.extend_from_slice(&(!len).to_le_bytes());
        z.extend_from_slice(chunk);
    }
    let (mut a, mut b) = (1u32, 0u32);
    for &v in &raw {
        a = (a + u32::from(v)) % 65_521;
        b = (b + a) % 65_521;
    }
    z.extend_from_slice(&((b << 16) | a).to_be_bytes());
    let mut out = b"\x89PNG\r\n\x1a\n".to_vec();
    let mut chunk = |kind: &[u8], data: &[u8]| {
        out.extend_from_slice(&u32::try_from(data.len()).unwrap().to_be_bytes());
        let mut body = kind.to_vec();
        body.extend_from_slice(data);
        out.extend_from_slice(&body);
        out.extend_from_slice(&crc32(&body).to_be_bytes());
    };
    let mut ihdr = Vec::new();
    ihdr.extend_from_slice(&u32::try_from(width).unwrap().to_be_bytes());
    ihdr.extend_from_slice(&u32::try_from(height).unwrap().to_be_bytes());
    ihdr.extend_from_slice(&[8, 6, 0, 0, 0]);
    chunk(b"IHDR", &ihdr);
    chunk(b"IDAT", &z);
    chunk(b"IEND", &[]);
    out
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.len() < 4 {
        eprintln!("usage: render FONT TEXT OUT.png [PX] [SCRIPT]");
        return;
    }
    let data = std::fs::read(&args[1]).expect("read font");
    let face = Face::parse(&data, 0).expect("parse");
    let px: f32 = args.get(4).and_then(|s| s.parse().ok()).unwrap_or(48.0);
    let script = args
        .get(5)
        .and_then(|s| Script::from_code(s))
        .unwrap_or(Script::LATIN);
    let glyphs = if let Some(range) = args[2].strip_prefix('@') {
        let (a, b) = range.split_once('-').expect("-last");
        let (a, b): (u16, u16) = (a.parse().unwrap(), b.parse().unwrap());
        (a..=b)
            .map(|g| bmux_fonts::shape::GlyphPosition {
                glyph_id: g,
                x_advance: i32::from(face.units_per_em()),
                ..Default::default()
            })
            .collect()
    } else {
        shape(&args[2], script, None, &[], &face)
    };
    let scale = px / f32::from(face.units_per_em());
    let total: f32 = glyphs.iter().map(|g| g.x_advance as f32 * scale).sum();
    let (w, h) = ((total.ceil() as usize + 20).max(1), (px * 1.6) as usize);
    let mut rgba = vec![255u8; w * h * 4];
    let baseline = px * 1.15;
    let mut pen = 10.0f32;
    for g in &glyphs {
        let gx = pen + g.x_offset as f32 * scale;
        let gy = baseline - g.y_offset as f32 * scale;
        if let Some(img) = face.render_color_glyph(g.glyph_id, 0, [0, 0, 0, 255], px, gx, gy) {
            for y in 0..img.height {
                for x in 0..img.width {
                    let (tx, ty) = (img.left + x as i32, img.top + y as i32);
                    if tx < 0 || ty < 0 || tx as usize >= w || ty as usize >= h {
                        continue;
                    }
                    let s = &img.rgba[(y * img.width + x) * 4..][..4];
                    let d = &mut rgba[(ty as usize * w + tx as usize) * 4..][..4];
                    let a = f32::from(s[3]) / 255.0;
                    for i in 0..3 {
                        d[i] = (f32::from(s[i]) * a + f32::from(d[i]) * (1.0 - a)).round() as u8;
                    }
                }
            }
        } else {
            let mask = face.rasterize(g.glyph_id, px, gx, gy);
            for y in 0..mask.height {
                for x in 0..mask.width {
                    let (tx, ty) = (mask.left + x as i32, mask.top + y as i32);
                    if tx < 0 || ty < 0 || tx as usize >= w || ty as usize >= h {
                        continue;
                    }
                    let c = 255 - mask.get(x, y);
                    let d = &mut rgba[(ty as usize * w + tx as usize) * 4..][..4];
                    for v in d.iter_mut().take(3) {
                        *v = (*v).min(c);
                    }
                }
            }
        }
        pen += g.x_advance as f32 * scale;
    }
    std::fs::write(&args[3], png(w, h, &rgba)).expect("write png");
}
