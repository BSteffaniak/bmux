//! Fallback mark positioning for fonts without `GPOS`: marks are placed around their base
//! from glyph extents and Unicode combining classes (`HarfBuzz`'s
//! `hb-ot-shape-fallback.cc`).

use super::Direction;
use super::buffer::{Info, Pos};
use super::unicode::{ccc, gc};
use crate::face::{Face, GlyphExtents};

/// Map Hebrew, Arabic, Thai, Lao and Tibetan classes (and Thai / Lao marks with class 0)
/// to the positional classes, before `GSUB`.
pub fn recategorize_marks(infos: &mut [Info]) {
    for info in infos {
        if info.gc == gc::NON_SPACING_MARK {
            info.ccc = recategorize(info.codepoint, info.ccc);
        }
    }
}

const fn recategorize(u: u32, class: u8) -> u8 {
    if class >= 200 {
        return class;
    }
    let mut class = class;
    if u & !0xFF == 0x0E00 {
        if class == 0 {
            match u {
                0x0E31 | 0x0E34..=0x0E37 | 0x0E47 | 0x0E4C..=0x0E4E => class = ccc::ABOVE_RIGHT,
                0x0EB1 | 0x0EB4..=0x0EB7 | 0x0EBB | 0x0ECC..=0x0ECD => class = ccc::ABOVE,
                0x0EBC => class = ccc::BELOW,
                _ => {}
            }
        } else if u == 0x0E3A {
            class = ccc::BELOW_RIGHT;
        }
    }
    match class {
        // Hebrew (modified classes).
        // Hebrew, Arabic (kasra, kasratan), Lao and Tibetan below marks.
        15..=25 | 30 | 33 | 118 | 129 | 131 => ccc::BELOW,
        13 => ccc::ATTACHED_ABOVE,
        // Shin dot, Thai tone marks.
        10 | 107 => ccc::ABOVE_RIGHT,
        11 | 14 => ccc::ABOVE_LEFT,
        // Arabic, Syriac, Lao and Tibetan above marks.
        26..=29 | 31 | 32 | 34..=36 | 122 | 132 => ccc::ABOVE,
        3 => ccc::BELOW_RIGHT,
        c => c,
    }
}

fn zero_mark_advances(infos: &[Info], pos: &mut [Pos], start: usize, end: usize, adjust: bool) {
    for i in start..end {
        if infos[i].gc == gc::NON_SPACING_MARK {
            if adjust {
                pos[i].x_offset -= pos[i].x_advance;
                pos[i].y_offset -= pos[i].y_advance;
            }
            pos[i].x_advance = 0;
            pos[i].y_advance = 0;
        }
    }
}

#[allow(clippy::too_many_lines)] // Both offset switches of position_mark.
fn position_mark(
    face: &Face<'_>,
    direction: Direction,
    base: &mut GlyphExtents,
    glyph: u16,
    pos: &mut Pos,
    class: u8,
) {
    let Some(mark) = face.glyph_extents(glyph) else {
        return;
    };
    let y_gap = i32::from(face.units_per_em()) / 16;
    pos.x_offset = 0;
    pos.y_offset = 0;
    match class {
        ccc::DOUBLE_BELOW | ccc::DOUBLE_ABOVE if direction == Direction::Ltr => {
            pos.x_offset += base.x_bearing + base.width - mark.width / 2 - mark.x_bearing;
        }
        ccc::DOUBLE_BELOW | ccc::DOUBLE_ABOVE if direction == Direction::Rtl => {
            pos.x_offset += base.x_bearing - mark.width / 2 - mark.x_bearing;
        }
        ccc::ATTACHED_BELOW_LEFT | ccc::BELOW_LEFT | ccc::ABOVE_LEFT => {
            pos.x_offset += base.x_bearing - mark.x_bearing;
        }
        ccc::ATTACHED_ABOVE_RIGHT | ccc::BELOW_RIGHT | ccc::ABOVE_RIGHT => {
            pos.x_offset += base.x_bearing + base.width - mark.width - mark.x_bearing;
        }
        _ => {
            pos.x_offset += base.x_bearing + (base.width - mark.width) / 2 - mark.x_bearing;
        }
    }
    match class {
        ccc::DOUBLE_BELOW
        | ccc::BELOW_LEFT
        | ccc::BELOW
        | ccc::BELOW_RIGHT
        | ccc::ATTACHED_BELOW_LEFT
        | ccc::ATTACHED_BELOW => {
            if matches!(
                class,
                ccc::DOUBLE_BELOW | ccc::BELOW_LEFT | ccc::BELOW | ccc::BELOW_RIGHT
            ) {
                base.height -= y_gap;
            }
            pos.y_offset = base.y_bearing + base.height - mark.y_bearing;
            if (y_gap > 0) == (pos.y_offset > 0) {
                base.height -= pos.y_offset;
                pos.y_offset = 0;
            }
            base.height += mark.height;
        }
        ccc::DOUBLE_ABOVE
        | ccc::ABOVE_LEFT
        | ccc::ABOVE
        | ccc::ABOVE_RIGHT
        | ccc::ATTACHED_ABOVE
        | ccc::ATTACHED_ABOVE_RIGHT => {
            if matches!(
                class,
                ccc::DOUBLE_ABOVE | ccc::ABOVE_LEFT | ccc::ABOVE | ccc::ABOVE_RIGHT
            ) {
                base.y_bearing += y_gap;
                base.height -= y_gap;
            }
            pos.y_offset = base.y_bearing - (mark.y_bearing + mark.height);
            if (y_gap > 0) != (pos.y_offset > 0) {
                let correction = -pos.y_offset / 2;
                base.y_bearing += correction;
                base.height -= correction;
                pos.y_offset += correction;
            }
            base.y_bearing -= mark.height;
            base.height += mark.height;
        }
        _ => {}
    }
}

#[allow(clippy::too_many_arguments)] // Mirrors position_around_base.
fn position_around_base(
    face: &Face<'_>,
    direction: Direction,
    infos: &[Info],
    pos: &mut [Pos],
    base: usize,
    end: usize,
    adjust: bool,
) {
    let Some(mut base_extents) = face.glyph_extents(infos[base].glyph) else {
        zero_mark_advances(infos, pos, base + 1, end, adjust);
        return;
    };
    base_extents.y_bearing += pos[base].y_offset;
    // Horizontal positioning uses the advance (works for zero-ink bases too).
    base_extents.x_bearing = 0;
    #[allow(clippy::cast_possible_truncation)] // Font-unit advances.
    {
        base_extents.width = face.advance(infos[base].glyph).round() as i32;
    }
    let lig_id = infos[base].lig_id;
    let num_lig_components = i32::from(if infos[base].lig_id != 0 && infos[base].lig_comp == 0 {
        infos[base].lig_num_comps.max(1)
    } else {
        1
    });
    let forward = direction.is_forward();
    let (mut x_offset, mut y_offset) = (0, 0);
    if forward {
        x_offset -= pos[base].x_advance;
        y_offset -= pos[base].y_advance;
    }
    let mut component_extents = base_extents;
    let mut last_lig_component = -1;
    let mut last_class = 255u8;
    let mut cluster_extents = base_extents;
    for i in base + 1..end {
        if infos[i].ccc != 0 {
            if num_lig_components > 1 {
                let this_lig_id = infos[i].lig_id;
                let mut this_component = i32::from(infos[i].lig_comp) - 1;
                if lig_id == 0 || lig_id != this_lig_id || this_component >= num_lig_components {
                    this_component = num_lig_components - 1;
                }
                if last_lig_component != this_component {
                    last_lig_component = this_component;
                    last_class = 255;
                    component_extents = base_extents;
                    let ltr = if direction.is_horizontal() {
                        direction == Direction::Ltr
                    } else {
                        true
                    };
                    if ltr {
                        component_extents.x_bearing +=
                            (this_component * component_extents.width) / num_lig_components;
                    } else {
                        component_extents.x_bearing += ((num_lig_components - 1 - this_component)
                            * component_extents.width)
                            / num_lig_components;
                    }
                    component_extents.width /= num_lig_components;
                }
            }
            let this_class = infos[i].ccc;
            if last_class != this_class {
                last_class = this_class;
                cluster_extents = component_extents;
            }
            position_mark(
                face,
                direction,
                &mut cluster_extents,
                infos[i].glyph,
                &mut pos[i],
                this_class,
            );
            pos[i].x_advance = 0;
            pos[i].y_advance = 0;
            pos[i].x_offset += x_offset;
            pos[i].y_offset += y_offset;
        } else if forward {
            x_offset -= pos[i].x_advance;
            y_offset -= pos[i].y_advance;
        } else {
            x_offset += pos[i].x_advance;
            y_offset += pos[i].y_advance;
        }
    }
}

fn position_cluster(
    face: &Face<'_>,
    direction: Direction,
    infos: &[Info],
    pos: &mut [Pos],
    start: usize,
    end: usize,
    adjust: bool,
) {
    if end - start < 2 {
        return;
    }
    let mut i = start;
    while i < end {
        if infos[i].is_unicode_mark() {
            i += 1;
            continue;
        }
        let mut j = i + 1;
        while j < end {
            if infos[j].hidden || infos[j].ignorable != 0 {
                j += 1;
                continue;
            }
            if !infos[j].is_unicode_mark() {
                break;
            }
            j += 1;
        }
        position_around_base(face, direction, infos, pos, i, j, adjust);
        i = j;
    }
}

/// Position marks around their bases (buffer in logical order, before reversal).
pub fn position_marks(
    face: &Face<'_>,
    direction: Direction,
    infos: &[Info],
    pos: &mut [Pos],
    adjust: bool,
) {
    let mut start = 0;
    for i in 1..infos.len() {
        if !infos[i].is_unicode_mark() && !infos[i].hidden && infos[i].ignorable == 0 {
            position_cluster(face, direction, infos, pos, start, i, adjust);
            start = i;
        }
    }
    position_cluster(face, direction, infos, pos, start, infos.len(), adjust);
}
