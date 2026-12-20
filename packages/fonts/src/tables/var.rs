//! Font variations: `fvar`, `avar`, item variation stores (shared by `HVAR`, `VVAR`,
//! `MVAR`, `GDEF`, `COLR` and `CFF2`), delta-set index maps, `HVAR`, `MVAR` and `gvar`.

use crate::reader::{Reader, Tag, u16_at, u32_at};

/// One variation axis from `fvar`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Axis {
    /// Axis tag (`wght`, `wdth`, `ital`, `slnt`, `opsz`, ...).
    pub tag: Tag,
    /// Minimum user-space value.
    pub min: f32,
    /// Default user-space value.
    pub default: f32,
    /// Maximum user-space value.
    pub max: f32,
    /// Whether the axis is hidden from user interfaces.
    pub hidden: bool,
    /// `name` ID of the axis name.
    pub name_id: u16,
}

/// A named instance from `fvar`.
#[derive(Debug, Clone, PartialEq)]
pub struct NamedInstance {
    /// `name` ID of the subfamily name.
    pub subfamily_name_id: u16,
    /// `name` ID of the PostScript name, if given.
    pub postscript_name_id: Option<u16>,
    /// User-space coordinates, one per axis.
    pub coordinates: Vec<f32>,
}

/// Parse the axes of `fvar`.
#[must_use]
pub fn fvar_axes(data: &[u8]) -> Vec<Axis> {
    let mut out = Vec::new();
    let (Some(offset), Some(count), Some(size)) =
        (u16_at(data, 4), u16_at(data, 8), u16_at(data, 10))
    else {
        return out;
    };
    for i in 0..usize::from(count) {
        let mut r = Reader::at(data, usize::from(offset) + i * usize::from(size));
        let (Some(tag), Some(min), Some(default), Some(max), Some(flags), Some(name_id)) =
            (r.tag(), r.fixed(), r.fixed(), r.fixed(), r.u16(), r.u16())
        else {
            break;
        };
        out.push(Axis {
            tag,
            min: min.min(default),
            default,
            max: max.max(default),
            hidden: flags & 1 != 0,
            name_id,
        });
    }
    out
}

/// Parse the named instances of `fvar`.
#[must_use]
pub fn fvar_instances(data: &[u8]) -> Vec<NamedInstance> {
    let mut out = Vec::new();
    let (Some(offset), Some(axes), Some(axis_size), Some(count), Some(size)) = (
        u16_at(data, 4),
        u16_at(data, 8),
        u16_at(data, 10),
        u16_at(data, 12),
        u16_at(data, 14),
    ) else {
        return out;
    };
    let base = usize::from(offset) + usize::from(axes) * usize::from(axis_size);
    for i in 0..usize::from(count) {
        let mut r = Reader::at(data, base + i * usize::from(size));
        let (Some(subfamily_name_id), Some(_)) = (r.u16(), r.u16()) else {
            break;
        };
        let coordinates: Option<Vec<f32>> = (0..axes).map(|_| r.fixed()).collect();
        let Some(coordinates) = coordinates else {
            break;
        };
        let postscript_name_id = if usize::from(size) >= 4 + usize::from(axes) * 4 + 2 {
            r.u16()
        } else {
            None
        };
        out.push(NamedInstance {
            subfamily_name_id,
            postscript_name_id,
            coordinates,
        });
    }
    out
}

/// Round a normalized coordinate to `F2Dot14` precision, as engines do.
#[must_use]
pub fn quantize(v: f32) -> f32 {
    (v.clamp(-1.0, 1.0) * 16384.0).round() / 16384.0
}

/// Normalize user coordinates (one per axis, `None` for default) and apply `avar`.
#[must_use]
pub fn normalize(axes: &[Axis], user: &[(Tag, f32)], avar: Option<&[u8]>) -> Vec<f32> {
    let mut coords: Vec<f32> = axes
        .iter()
        .map(|axis| {
            let Some(&(_, v)) = user.iter().rev().find(|(tag, _)| *tag == axis.tag) else {
                return 0.0;
            };
            let v = v.clamp(axis.min, axis.max);
            let n = if v < axis.default {
                if axis.default > axis.min {
                    (v - axis.default) / (axis.default - axis.min)
                } else {
                    0.0
                }
            } else if v > axis.default {
                if axis.max > axis.default {
                    (v - axis.default) / (axis.max - axis.default)
                } else {
                    0.0
                }
            } else {
                0.0
            };
            quantize(n)
        })
        .collect();
    if let Some(avar) = avar {
        apply_avar(avar, &mut coords);
    }
    coords
}

#[allow(clippy::many_single_char_names)] // Segment-map pairs.
fn apply_avar(data: &[u8], coords: &mut [f32]) {
    let Some(count) = u16_at(data, 6) else {
        return;
    };
    let mut r = Reader::at(data, 8);
    for i in 0..usize::from(count) {
        let Some(pairs) = r.u16() else {
            return;
        };
        let map: Option<Vec<(f32, f32)>> = (0..pairs)
            .map(|_| Some((r.f2dot14()?, r.f2dot14()?)))
            .collect();
        let Some(map) = map else {
            return;
        };
        let Some(v) = coords.get_mut(i) else {
            continue;
        };
        if map.len() < 2 {
            continue;
        }
        let x = *v;
        let mut out = x;
        if x <= map[0].0 {
            out = map[0].1 + (x - map[0].0);
        } else if let Some(last) = map.last()
            && x >= last.0
        {
            out = last.1 + (x - last.0);
        } else {
            for w in map.windows(2) {
                let ((a, av), (b, bv)) = (w[0], w[1]);
                if x >= a && x <= b {
                    out = if b > a {
                        av + (x - a) * (bv - av) / (b - a)
                    } else {
                        av
                    };
                    break;
                }
            }
        }
        *v = quantize(out);
    }
}

/// The scalar of one axis of a region for coordinate `v`.
fn axis_scalar(start: f32, peak: f32, end: f32, v: f32) -> f32 {
    if start > peak || peak > end || (start < 0.0 && end > 0.0) || peak == 0.0 {
        return 1.0;
    }
    if v < start || v > end {
        return 0.0;
    }
    if (v - peak).abs() < f32::EPSILON {
        return 1.0;
    }
    if v < peak {
        if peak - start > 0.0 {
            (v - start) / (peak - start)
        } else {
            1.0
        }
    } else if end - peak > 0.0 {
        (end - v) / (end - peak)
    } else {
        1.0
    }
}

/// An item variation store.
#[derive(Debug, Clone, Copy)]
pub struct ItemVariationStore<'a> {
    data: &'a [u8],
}

impl<'a> ItemVariationStore<'a> {
    /// A store over `data` (starting at the store header).
    #[must_use]
    pub const fn new(data: &'a [u8]) -> Self {
        Self { data }
    }

    fn region_scalar(&self, region: u16, coords: &[f32]) -> f32 {
        let Some(list) = u32_at(self.data, 2) else {
            return 0.0;
        };
        let list = list as usize;
        let (Some(axes), Some(count)) = (u16_at(self.data, list), u16_at(self.data, list + 2))
        else {
            return 0.0;
        };
        if region >= count {
            return 0.0;
        }
        let mut scalar = 1.0;
        let base = list + 4 + usize::from(region) * usize::from(axes) * 6;
        for a in 0..usize::from(axes) {
            let mut r = Reader::at(self.data, base + a * 6);
            let (Some(start), Some(peak), Some(end)) = (r.f2dot14(), r.f2dot14(), r.f2dot14())
            else {
                return 0.0;
            };
            let v = coords.get(a).copied().unwrap_or(0.0);
            scalar *= axis_scalar(start, peak, end, v);
            if scalar == 0.0 {
                break;
            }
        }
        scalar
    }

    /// The region indices of variation data `outer`.
    #[must_use]
    pub fn region_indices(&self, outer: u16) -> Vec<u16> {
        let Some(data) = self.item_data(outer) else {
            return Vec::new();
        };
        let count = u16_at(data, 4).unwrap_or(0);
        (0..count)
            .filter_map(|i| u16_at(data, 6 + usize::from(i) * 2))
            .collect()
    }

    /// The scalars of the regions of variation data `outer` at `coords` (for CFF2 blends).
    #[must_use]
    pub fn region_scalars(&self, outer: u16, coords: &[f32]) -> Vec<f32> {
        self.region_indices(outer)
            .into_iter()
            .map(|r| self.region_scalar(r, coords))
            .collect()
    }

    fn item_data(&self, outer: u16) -> Option<&'a [u8]> {
        let count = u16_at(self.data, 6)?;
        if outer >= count {
            return None;
        }
        let offset = u32_at(self.data, 8 + usize::from(outer) * 4)? as usize;
        self.data.get(offset..)
    }

    /// The interpolated delta of item (`outer`, `inner`) at normalized `coords`.
    #[must_use]
    pub fn delta(&self, outer: u16, inner: u16, coords: &[f32]) -> f32 {
        if coords.iter().all(|&c| c == 0.0) {
            return 0.0;
        }
        let Some(data) = self.item_data(outer) else {
            return 0.0;
        };
        let (Some(items), Some(word_count), Some(regions)) =
            (u16_at(data, 0), u16_at(data, 2), u16_at(data, 4))
        else {
            return 0.0;
        };
        if inner >= items {
            return 0.0;
        }
        let long = word_count & 0x8000 != 0;
        let words = usize::from(word_count & 0x7fff).min(usize::from(regions));
        let (big, small) = if long { (4, 2) } else { (2, 1) };
        let row = words * big + (usize::from(regions) - words) * small;
        let base = 6 + usize::from(regions) * 2 + usize::from(inner) * row;
        let mut r = Reader::at(data, base);
        let mut total = 0.0f32;
        for i in 0..usize::from(regions) {
            let delta = if i < words {
                #[allow(clippy::cast_precision_loss)] // 32-bit deltas are rare and small.
                if long {
                    r.i32().map(|v| v as f32)
                } else {
                    r.i16().map(f32::from)
                }
            } else if long {
                r.i16().map(f32::from)
            } else {
                r.i8().map(f32::from)
            };
            let Some(delta) = delta else {
                return total;
            };
            if delta == 0.0 {
                continue;
            }
            let region = u16_at(data, 6 + i * 2).unwrap_or(u16::MAX);
            total = delta.mul_add(self.region_scalar(region, coords), total);
        }
        total
    }
}

/// Look up a delta-set index map entry: (outer, inner).
#[must_use]
pub fn delta_set_index(map: &[u8], index: u32) -> Option<(u16, u16)> {
    let format = *map.first()?;
    let entry_format = *map.get(1)?;
    let (count, base) = if format == 0 {
        (u32::from(u16_at(map, 2)?), 4)
    } else {
        (u32_at(map, 2)?, 6)
    };
    if count == 0 {
        return None;
    }
    let index = index.min(count - 1) as usize;
    let size = usize::from((entry_format & 0x30) >> 4) + 1;
    let inner_bits = u32::from(entry_format & 0x0f) + 1;
    let bytes = crate::reader::slice(map, base + index * size, size)?;
    let value = bytes.iter().fold(0u32, |acc, &b| (acc << 8) | u32::from(b));
    let outer = u16::try_from(value >> inner_bits).ok()?;
    let inner = u16::try_from(value & ((1 << inner_bits) - 1)).ok()?;
    Some((outer, inner))
}

/// The advance-width delta for `glyph` from `HVAR` (or `VVAR`).
#[must_use]
pub fn hvar_advance_delta(hvar: &[u8], glyph: u16, coords: &[f32]) -> f32 {
    let Some(store) = u32_at(hvar, 4) else {
        return 0.0;
    };
    let Some(store_data) = hvar.get(store as usize..) else {
        return 0.0;
    };
    let mapping = u32_at(hvar, 8).unwrap_or(0) as usize;
    let (outer, inner) = if mapping == 0 {
        (0, glyph)
    } else {
        match hvar
            .get(mapping..)
            .and_then(|m| delta_set_index(m, u32::from(glyph)))
        {
            Some(pair) => pair,
            None => return 0.0,
        }
    };
    ItemVariationStore::new(store_data).delta(outer, inner, coords)
}

/// The `MVAR` delta for metric `tag` (`hasc`, `hdsc`, `hlgp`, `xhgt`, `cpht`, ...).
#[must_use]
pub fn mvar_delta(mvar: &[u8], tag: Tag, coords: &[f32]) -> f32 {
    let (Some(size), Some(count), Some(store)) =
        (u16_at(mvar, 6), u16_at(mvar, 8), u16_at(mvar, 10))
    else {
        return 0.0;
    };
    if store == 0 || size < 8 {
        return 0.0;
    }
    for i in 0..usize::from(count) {
        let mut r = Reader::at(mvar, 12 + i * usize::from(size));
        let (Some(t), Some(outer), Some(inner)) = (r.tag(), r.u16(), r.u16()) else {
            break;
        };
        if t == tag {
            return mvar.get(usize::from(store)..).map_or(0.0, |d| {
                ItemVariationStore::new(d).delta(outer, inner, coords)
            });
        }
    }
    0.0
}

/// `gvar` deltas for one glyph.
#[derive(Debug, Clone, Copy)]
pub struct Gvar<'a> {
    data: &'a [u8],
}

#[allow(clippy::option_option)] // None = malformed, Some(None) = all points.
fn read_packed_points(r: &mut Reader<'_>, total: usize) -> Option<Option<Vec<usize>>> {
    let first = r.u8()?;
    let count = if first & 0x80 != 0 {
        (usize::from(first & 0x7f) << 8) | usize::from(r.u8()?)
    } else {
        usize::from(first)
    };
    if count == 0 {
        return Some(None);
    }
    let mut points = Vec::with_capacity(count.min(total.max(1)));
    let mut last = 0usize;
    while points.len() < count {
        let control = r.u8()?;
        let run = usize::from(control & 0x7f) + 1;
        for _ in 0..run {
            if points.len() >= count {
                break;
            }
            let delta = if control & 0x80 != 0 {
                usize::from(r.u16()?)
            } else {
                usize::from(r.u8()?)
            };
            last += delta;
            points.push(last);
        }
    }
    Some(Some(points))
}

fn read_packed_deltas(r: &mut Reader<'_>, count: usize) -> Option<Vec<f32>> {
    let mut out = Vec::with_capacity(count);
    while out.len() < count {
        let control = r.u8()?;
        let run = usize::from(control & 0x3f) + 1;
        for _ in 0..run {
            if out.len() >= count {
                break;
            }
            let v = match control & 0xc0 {
                0x80 => 0.0,
                0x40 => f32::from(r.i16()?),
                // Reserved combination: treat as 32-bit deltas.
                #[allow(clippy::cast_precision_loss)]
                0xc0 => r.i32()? as f32,
                _ => f32::from(r.i8()?),
            };
            out.push(v);
        }
    }
    Some(out)
}

impl<'a> Gvar<'a> {
    /// A `gvar` table.
    #[must_use]
    pub const fn new(data: &'a [u8]) -> Self {
        Self { data }
    }

    fn glyph_data(&self, glyph: u16) -> Option<&'a [u8]> {
        let count = u16_at(self.data, 12)?;
        if glyph >= count {
            return None;
        }
        let flags = u16_at(self.data, 14)?;
        let array = u32_at(self.data, 16)? as usize;
        let g = usize::from(glyph);
        let (start, end) = if flags & 1 != 0 {
            (
                u32_at(self.data, 20 + g * 4)? as usize,
                u32_at(self.data, 24 + g * 4)? as usize,
            )
        } else {
            (
                usize::from(u16_at(self.data, 20 + g * 2)?) * 2,
                usize::from(u16_at(self.data, 22 + g * 2)?) * 2,
            )
        };
        if end <= start {
            return None;
        }
        self.data.get(array + start..array + end)
    }

    /// Apply the deltas for `glyph` at `coords` to `points` (including the four phantom
    /// points at the end). `contour_ends` drives IUP for simple glyphs; composite glyphs
    /// pass `None` (unreferenced points keep a zero delta).
    pub fn apply(
        &self,
        glyph: u16,
        coords: &[f32],
        points: &mut [(f32, f32)],
        contour_ends: Option<&[usize]>,
    ) {
        if coords.iter().all(|&c| c == 0.0) {
            return;
        }
        let _ = self.try_apply(glyph, coords, points, contour_ends);
    }

    #[allow(clippy::too_many_lines)] // The tuple-variation store walk of the gvar spec.
    fn try_apply(
        &self,
        glyph: u16,
        coords: &[f32],
        points: &mut [(f32, f32)],
        contour_ends: Option<&[usize]>,
    ) -> Option<()> {
        let axis_count = usize::from(u16_at(self.data, 4)?);
        let shared_count = u16_at(self.data, 6)?;
        let shared_offset = u32_at(self.data, 8)? as usize;
        let data = self.glyph_data(glyph)?;
        let mut header = Reader::new(data);
        let tuple_count = header.u16()?;
        let data_offset = usize::from(header.u16()?);
        let mut serialized = Reader::at(data, data_offset);
        let total = points.len();
        let shared_points = if tuple_count & 0x8000 != 0 {
            read_packed_points(&mut serialized, total)?
        } else {
            None
        };
        let original: Vec<(f32, f32)> = points.to_vec();
        let mut accum = vec![(0.0f32, 0.0f32); total];
        for _ in 0..(tuple_count & 0x0fff) {
            let size = usize::from(header.u16()?);
            let index = header.u16()?;
            let mut peak = vec![0.0f32; axis_count];
            if index & 0x8000 != 0 {
                for p in &mut peak {
                    *p = header.f2dot14()?;
                }
            } else {
                let shared = index & 0x0fff;
                if shared >= shared_count {
                    return None;
                }
                let mut r = Reader::at(
                    self.data,
                    shared_offset + usize::from(shared) * axis_count * 2,
                );
                for p in &mut peak {
                    *p = r.f2dot14()?;
                }
            }
            let region = if index & 0x4000 != 0 {
                let mut start = vec![0.0f32; axis_count];
                let mut end = vec![0.0f32; axis_count];
                for s in &mut start {
                    *s = header.f2dot14()?;
                }
                for e in &mut end {
                    *e = header.f2dot14()?;
                }
                Some((start, end))
            } else {
                None
            };
            let tuple_start = serialized.pos();
            let next = tuple_start + size;
            let mut scalar = 1.0f32;
            for (a, &p) in peak.iter().enumerate() {
                let v = coords.get(a).copied().unwrap_or(0.0);
                if p == 0.0 {
                    continue;
                }
                let s = if let Some((start, end)) = &region {
                    let (s, e) = (start[a], end[a]);
                    if v < s || v > e {
                        0.0
                    } else if (v - p).abs() < f32::EPSILON {
                        1.0
                    } else if v < p {
                        if p - s > 0.0 { (v - s) / (p - s) } else { 1.0 }
                    } else if e - p > 0.0 {
                        (e - v) / (e - p)
                    } else {
                        1.0
                    }
                } else if v == 0.0 || v < p.min(0.0) || v > p.max(0.0) {
                    0.0
                } else {
                    v / p
                };
                scalar *= s;
                if scalar == 0.0 {
                    break;
                }
            }
            if scalar == 0.0 {
                serialized.seek(next);
                continue;
            }
            let private = if index & 0x2000 != 0 {
                Some(read_packed_points(&mut serialized, total)?)
            } else {
                None
            };
            let indices = private
                .as_ref()
                .map_or(shared_points.as_ref(), Option::as_ref);
            let n = indices.map_or(total, Vec::len);
            let dx = read_packed_deltas(&mut serialized, n)?;
            let dy = read_packed_deltas(&mut serialized, n)?;
            serialized.seek(next);
            match indices {
                None => {
                    for (i, a) in accum.iter_mut().enumerate() {
                        a.0 = dx[i].mul_add(scalar, a.0);
                        a.1 = dy[i].mul_add(scalar, a.1);
                    }
                }
                Some(indices) => {
                    let mut touched = vec![false; total];
                    let mut deltas = vec![(0.0f32, 0.0f32); total];
                    for (k, &i) in indices.iter().enumerate() {
                        if i < total {
                            touched[i] = true;
                            deltas[i] = (dx[k], dy[k]);
                        }
                    }
                    if let Some(ends) = contour_ends {
                        iup(&original, &mut deltas, &touched, ends);
                    }
                    for (a, d) in accum.iter_mut().zip(&deltas) {
                        a.0 = d.0.mul_add(scalar, a.0);
                        a.1 = d.1.mul_add(scalar, a.1);
                    }
                }
            }
        }
        for (p, a) in points.iter_mut().zip(&accum) {
            p.0 += a.0;
            p.1 += a.1;
        }
        Some(())
    }
}

/// Interpolate untouched points per contour (the `gvar` IUP step).
fn iup(original: &[(f32, f32)], deltas: &mut [(f32, f32)], touched: &[bool], ends: &[usize]) {
    let mut start = 0usize;
    for &end in ends {
        if end >= original.len() || end < start {
            break;
        }
        let refs: Vec<usize> = (start..=end).filter(|&i| touched[i]).collect();
        if !refs.is_empty() && refs.len() <= end - start {
            for axis in 0..2 {
                let get = |p: (f32, f32)| if axis == 0 { p.0 } else { p.1 };
                for (k, &a) in refs.iter().enumerate() {
                    let b = refs[(k + 1) % refs.len()];
                    let (ca, cb) = (get(original[a]), get(original[b]));
                    let (da, db) = (get(deltas[a]), get(deltas[b]));
                    let mut i = if a == end { start } else { a + 1 };
                    while i != b {
                        let c = get(original[i]);
                        let d = if refs.len() == 1 {
                            da
                        } else if (ca - cb).abs() < f32::EPSILON {
                            if (da - db).abs() < f32::EPSILON {
                                da
                            } else {
                                0.0
                            }
                        } else {
                            let (lo_c, lo_d, hi_c, hi_d) = if ca < cb {
                                (ca, da, cb, db)
                            } else {
                                (cb, db, ca, da)
                            };
                            if c <= lo_c {
                                lo_d
                            } else if c >= hi_c {
                                hi_d
                            } else {
                                lo_d + (c - lo_c) * (hi_d - lo_d) / (hi_c - lo_c)
                            }
                        };
                        if axis == 0 {
                            deltas[i].0 = d;
                        } else {
                            deltas[i].1 = d;
                        }
                        i = if i == end { start } else { i + 1 };
                    }
                }
            }
        }
        start = end + 1;
    }
}
