//! Lossy VP8 keyframe decoding (RFC 6386), reproducing libwebp's output.
//!
//! The whole frame is reconstructed unfiltered (intra prediction reads
//! unfiltered neighbours), then loop-filtered macroblock by macroblock in
//! raster order, then converted to RGB.

mod bool_decoder;
mod filter;
mod idct;
mod predict;
mod tables;
mod yuv;

use bool_decoder::BoolDecoder;
use filter::Strength;
use predict::{BPS, DC_NO_LEFT, DC_NO_TOP, DC_NO_TOP_LEFT, DC_PRED, H_PRED, TM_PRED, V_PRED};
use tables::{AC_TABLE, BMODES_PROBA, COEFFS_PROBA0, COEFFS_UPDATE_PROBA, DC_TABLE};

use super::zeroed;

const NUM_SEGMENTS: usize = 4;

/// Coefficient band of each position, plus a sentinel.
const BANDS: [usize; 17] = [0, 1, 2, 3, 6, 4, 5, 6, 6, 6, 6, 6, 6, 6, 6, 7, 0];
const ZIGZAG: [usize; 16] = [0, 1, 4, 8, 5, 2, 3, 6, 9, 12, 13, 10, 7, 11, 14, 15];
const CAT3: &[u8] = &[173, 148, 140];
const CAT4: &[u8] = &[176, 155, 140, 135];
const CAT5: &[u8] = &[180, 157, 141, 134, 130];
const CAT6: &[u8] = &[254, 254, 243, 230, 196, 177, 153, 140, 133, 130, 129];

// Offsets of the luma and chroma blocks in the work buffer.
const Y_OFF: usize = BPS + 8;
const U_OFF: usize = Y_OFF + 16 * BPS + BPS;
const V_OFF: usize = U_OFF + 16;
const WORK_SIZE: usize = BPS * 17 + BPS * 9;

type Probas = [[[[u8; 11]; 3]; 8]; 4];

/// Width and height of a VP8 keyframe.
///
/// # Errors
/// Returns an error for a truncated, non-key or malformed frame header.
pub(super) fn dimensions(data: &[u8]) -> Result<(u32, u32), String> {
    if data.len() < 10 {
        return Err("truncated VP8 frame header".into());
    }
    let bits = super::le24(&data[..3]);
    if bits & 1 != 0 {
        return Err("VP8 frame is not a keyframe".into());
    }
    if (bits >> 1) & 7 > 3 {
        return Err("invalid VP8 profile".into());
    }
    if (bits >> 4) & 1 == 0 {
        return Err("VP8 frame is not displayable".into());
    }
    if (bits >> 5) as usize >= data.len() {
        return Err("invalid VP8 partition length".into());
    }
    if data[3..6] != [0x9d, 0x01, 0x2a] {
        return Err("invalid VP8 start code".into());
    }
    let w = u32::from(u16::from_le_bytes([data[6], data[7]]) & 0x3fff);
    let h = u32::from(u16::from_le_bytes([data[8], data[9]]) & 0x3fff);
    if w == 0 || h == 0 {
        return Err("VP8 frame has no pixels".into());
    }
    Ok((w, h))
}

/// Dequantization factors (DC, AC) of one segment.
#[derive(Clone, Copy, Default)]
struct Quant {
    y1: [i32; 2],
    y2: [i32; 2],
    uv: [i32; 2],
}

/// Loop filter parameters of one macroblock.
#[derive(Clone, Copy, Default)]
struct FilterInfo {
    limit: i32,
    interior: i32,
    hev_thresh: i32,
    inner: bool,
}

/// Non-zero flags of the blocks along a macroblock edge.
#[derive(Clone, Copy, Default)]
struct Nz {
    y: [bool; 4],
    u: [bool; 2],
    v: [bool; 2],
    dc: bool,
}

struct Header {
    segment_probas: [u8; 3],
    update_map: bool,
    quant: [Quant; NUM_SEGMENTS],
    /// Per segment, for 16x16 and 4x4 macroblocks.
    filters: [[FilterInfo; 2]; NUM_SEGMENTS],
    filter_type: u8,
    probas: Box<Probas>,
    skip_proba: Option<u8>,
}

/// Segment quantizer settings, consumed by [`read_quant`].
struct SegmentQuant {
    use_segment: bool,
    absolute: bool,
    quant: [i32; NUM_SEGMENTS],
}

fn read_header(br: &mut BoolDecoder<'_>) -> Result<(Header, SegmentQuant), String> {
    let _color_space = br.flag();
    let _clamping = br.flag();
    // Segments (RFC 6386 section 9.3).
    let use_segment = br.flag();
    let mut update_map = false;
    let mut absolute = true;
    let mut seg_quant = [0i32; NUM_SEGMENTS];
    let mut seg_filter = [0i32; NUM_SEGMENTS];
    let mut segment_probas = [255u8; 3];
    if use_segment {
        update_map = br.flag();
        if br.flag() {
            absolute = br.flag();
            for q in &mut seg_quant {
                *q = if br.flag() { br.signed(7) } else { 0 };
            }
            for f in &mut seg_filter {
                *f = if br.flag() { br.signed(6) } else { 0 };
            }
        }
        if update_map {
            for p in &mut segment_probas {
                *p = if br.flag() { br.literal(8) as u8 } else { 255 };
            }
        }
    }
    if br.eof() {
        return Err("truncated VP8 segment header".into());
    }
    // Loop filter (section 9.4).
    let simple = br.flag();
    let level = br.literal(6) as i32;
    let sharpness = br.literal(3) as i32;
    let mut ref_delta = 0;
    let mut mode_delta = 0;
    if br.flag() && br.flag() {
        for i in 0..4 {
            if br.flag() {
                let v = br.signed(6);
                if i == 0 {
                    ref_delta = v;
                }
            }
        }
        for i in 0..4 {
            if br.flag() {
                let v = br.signed(6);
                if i == 0 {
                    mode_delta = v;
                }
            }
        }
    }
    let filter_type = match (level, simple) {
        (0, _) => 0,
        (_, true) => 1,
        _ => 2,
    };
    if br.eof() {
        return Err("truncated VP8 filter header".into());
    }
    let header = Header {
        segment_probas,
        update_map,
        quant: [Quant::default(); NUM_SEGMENTS],
        filters: filter_strengths(&FilterParams {
            use_segment,
            absolute,
            seg_filter,
            level,
            sharpness,
            ref_delta,
            mode_delta,
        }),
        filter_type,
        probas: Box::new(COEFFS_PROBA0),
        skip_proba: None,
    };
    let segments = SegmentQuant {
        use_segment,
        absolute,
        quant: seg_quant,
    };
    Ok((header, segments))
}

struct FilterParams {
    use_segment: bool,
    absolute: bool,
    seg_filter: [i32; NUM_SEGMENTS],
    level: i32,
    sharpness: i32,
    ref_delta: i32,
    mode_delta: i32,
}

fn filter_strengths(p: &FilterParams) -> [[FilterInfo; 2]; NUM_SEGMENTS] {
    let mut out = [[FilterInfo::default(); 2]; NUM_SEGMENTS];
    for (s, infos) in out.iter_mut().enumerate() {
        let base = if p.use_segment {
            p.seg_filter[s] + if p.absolute { 0 } else { p.level }
        } else {
            p.level
        };
        for (i4x4, info) in infos.iter_mut().enumerate() {
            // Intra frames use the first reference and mode deltas.
            let mut level = base + p.ref_delta;
            if i4x4 == 1 {
                level += p.mode_delta;
            }
            let level = level.clamp(0, 63);
            if level > 0 {
                let mut interior = level;
                if p.sharpness > 0 {
                    interior >>= if p.sharpness > 4 { 2 } else { 1 };
                    interior = interior.min(9 - p.sharpness);
                }
                let interior = interior.max(1);
                *info = FilterInfo {
                    limit: 2 * level + interior,
                    interior,
                    hev_thresh: match level {
                        40.. => 2,
                        15.. => 1,
                        _ => 0,
                    },
                    inner: i4x4 == 1,
                };
            } else {
                info.inner = i4x4 == 1;
            }
        }
    }
    out
}

fn read_quant(br: &mut BoolDecoder<'_>, header: &mut Header, segments: &SegmentQuant) {
    let (use_segment, absolute, seg_quant) =
        (segments.use_segment, segments.absolute, segments.quant);
    let base = br.literal(7) as i32;
    let mut delta = || if br.flag() { br.signed(4) } else { 0 };
    let (y1_dc, y2_dc, y2_ac, uv_dc, uv_ac) = (delta(), delta(), delta(), delta(), delta());
    let dc = |q: i32| i32::from(DC_TABLE[q.clamp(0, 127) as usize]);
    let ac = |q: i32| i32::from(AC_TABLE[q.clamp(0, 127) as usize]);
    for (s, quant) in header.quant.iter_mut().enumerate() {
        let q = if use_segment {
            seg_quant[s] + if absolute { 0 } else { base }
        } else {
            base
        };
        *quant = Quant {
            y1: [dc(q + y1_dc), ac(q)],
            y2: [dc(q + y2_dc) * 2, ((ac(q + y2_ac) * 101_581) >> 16).max(8)],
            uv: [
                i32::from(DC_TABLE[(q + uv_dc).clamp(0, 117) as usize]),
                ac(q + uv_ac),
            ],
        };
    }
}

fn read_probas(br: &mut BoolDecoder<'_>, header: &mut Header) {
    for (t, bands) in header.probas.iter_mut().enumerate() {
        for (b, contexts) in bands.iter_mut().enumerate() {
            for (c, probas) in contexts.iter_mut().enumerate() {
                for (p, proba) in probas.iter_mut().enumerate() {
                    if br.bit(COEFFS_UPDATE_PROBA[t][b][c][p]) {
                        *proba = br.literal(8) as u8;
                    }
                }
            }
        }
    }
    header.skip_proba = br.flag().then(|| br.literal(8) as u8);
}

/// Split the data after the first partition into the token partitions.
fn partitions<'a>(
    br: &mut BoolDecoder<'_>,
    data: &'a [u8],
) -> Result<Vec<BoolDecoder<'a>>, String> {
    let count = 1usize << br.literal(2);
    let sizes_len = 3 * (count - 1);
    let sizes = data
        .get(..sizes_len)
        .ok_or("truncated VP8 partition sizes")?;
    let mut start = sizes_len;
    let mut parts = Vec::with_capacity(count);
    for size in sizes.as_chunks::<3>().0 {
        let size = (super::le24(size) as usize).min(data.len() - start);
        parts.push(BoolDecoder::new(&data[start..start + size]));
        start += size;
    }
    if start >= data.len() {
        return Err("truncated VP8 partitions".into());
    }
    parts.push(BoolDecoder::new(&data[start..]));
    Ok(parts)
}

/// Prediction modes of one macroblock.
struct Modes {
    segment: usize,
    skip: bool,
    is_i4x4: bool,
    /// The 16x16 mode, or the sixteen 4x4 modes in raster order.
    luma: [u8; 16],
    chroma: u8,
}

fn read_modes(
    br: &mut BoolDecoder<'_>,
    header: &Header,
    top: &mut [u8],
    left: &mut [u8; 4],
) -> Modes {
    let p = header.segment_probas;
    let segment = if header.update_map {
        if br.bit(p[0]) {
            2 + usize::from(br.bit(p[2]))
        } else {
            usize::from(br.bit(p[1]))
        }
    } else {
        0
    };
    let skip = header.skip_proba.is_some_and(|p| br.bit(p));
    let is_i4x4 = !br.bit(145);
    let mut luma = [0u8; 16];
    if is_i4x4 {
        for y in 0..4 {
            let mut mode = left[y];
            for x in 0..4 {
                let prob = &BMODES_PROBA[usize::from(top[x])][usize::from(mode)];
                mode = if !br.bit(prob[0]) {
                    0 // B_DC_PRED
                } else if !br.bit(prob[1]) {
                    1 // B_TM_PRED
                } else if !br.bit(prob[2]) {
                    2 // B_VE_PRED
                } else if !br.bit(prob[3]) {
                    if !br.bit(prob[4]) {
                        3 // B_HE_PRED
                    } else if !br.bit(prob[5]) {
                        4 // B_RD_PRED
                    } else {
                        5 // B_VR_PRED
                    }
                } else if !br.bit(prob[6]) {
                    6 // B_LD_PRED
                } else if !br.bit(prob[7]) {
                    7 // B_VL_PRED
                } else if !br.bit(prob[8]) {
                    8 // B_HD_PRED
                } else {
                    9 // B_HU_PRED
                };
                top[x] = mode;
                luma[y * 4 + x] = mode;
            }
            left[y] = mode;
        }
    } else {
        let mode = if br.bit(156) {
            if br.bit(128) { TM_PRED } else { H_PRED }
        } else if br.bit(163) {
            V_PRED
        } else {
            DC_PRED
        };
        luma[0] = mode;
        top[..4].fill(mode);
        left.fill(mode);
    }
    let chroma = if !br.bit(142) {
        DC_PRED
    } else if !br.bit(114) {
        V_PRED
    } else if br.bit(183) {
        TM_PRED
    } else {
        H_PRED
    };
    Modes {
        segment,
        skip,
        is_i4x4,
        luma,
        chroma,
    }
}

fn large_value(br: &mut BoolDecoder<'_>, p: &[u8; 11]) -> i32 {
    if !br.bit(p[3]) {
        if br.bit(p[4]) {
            3 + i32::from(br.bit(p[5]))
        } else {
            2
        }
    } else if !br.bit(p[6]) {
        if br.bit(p[7]) {
            7 + 2 * i32::from(br.bit(165)) + i32::from(br.bit(145))
        } else {
            5 + i32::from(br.bit(159))
        }
    } else {
        let bit1 = usize::from(br.bit(p[8]));
        let bit0 = usize::from(br.bit(p[9 + bit1]));
        let cat = 2 * bit1 + bit0;
        let table = [CAT3, CAT4, CAT5, CAT6][cat];
        let v = table
            .iter()
            .fold(0, |v, &prob| 2 * v + i32::from(br.bit(prob)));
        v + 3 + (8 << cat)
    }
}

/// Decode one block's coefficients from position `n`, dequantized into
/// `out` in raster order. Returns one past the last non-zero position.
fn coefficients(
    br: &mut BoolDecoder<'_>,
    probas: &[[[u8; 11]; 3]; 8],
    ctx: usize,
    dq: [i32; 2],
    mut n: usize,
    out: &mut [i16],
) -> usize {
    let mut p = &probas[BANDS[n]][ctx];
    while n < 16 {
        if !br.bit(p[0]) {
            return n;
        }
        while !br.bit(p[1]) {
            n += 1;
            if n == 16 {
                return 16;
            }
            p = &probas[BANDS[n]][0];
        }
        let v = if br.bit(p[2]) {
            let v = large_value(br, p);
            p = &probas[BANDS[n + 1]][2];
            v
        } else {
            p = &probas[BANDS[n + 1]][1];
            1
        };
        let v = if br.bit(0x80) { -v } else { v };
        // Products are truncated to 16 bits, as in libwebp.
        out[ZIGZAG[n]] = (v * dq[usize::from(n > 0)]) as i16;
        n += 1;
    }
    16
}

/// Parse a macroblock's residuals into `coeffs` (16 luma, 4 U and 4 V
/// blocks). Returns whether any block has coefficients, as libwebp counts
/// them for the loop filter.
fn residuals(
    br: &mut BoolDecoder<'_>,
    header: &Header,
    modes: &Modes,
    top: &mut Nz,
    left: &mut Nz,
    coeffs: &mut [i16; 384],
) -> bool {
    let probas = &header.probas;
    let q = header.quant[modes.segment];
    let coded = |nz: usize, dc: i16| nz > 1 || dc != 0;
    let mut any = false;
    let first = if modes.is_i4x4 {
        0
    } else {
        let mut dc = [0i16; 16];
        let ctx = usize::from(top.dc) + usize::from(left.dc);
        let nz = coefficients(br, &probas[1], ctx, q.y2, 0, &mut dc);
        top.dc = nz > 0;
        left.dc = nz > 0;
        idct::inverse_wht(&dc, coeffs);
        1
    };
    let luma_probas = &probas[if modes.is_i4x4 { 3 } else { 0 }];
    for y in 0..4 {
        for x in 0..4 {
            let block = &mut coeffs[(y * 4 + x) * 16..][..16];
            let ctx = usize::from(top.y[x]) + usize::from(left.y[y]);
            let nz = coefficients(br, luma_probas, ctx, q.y1, first, block);
            top.y[x] = nz > first;
            left.y[y] = nz > first;
            any |= coded(nz, block[0]);
        }
    }
    for (plane, base) in [(0, 16), (1, 20)] {
        for y in 0..2 {
            for x in 0..2 {
                let block = &mut coeffs[(base + y * 2 + x) * 16..][..16];
                let (t, l) = if plane == 0 {
                    (&mut top.u[x], &mut left.u[y])
                } else {
                    (&mut top.v[x], &mut left.v[y])
                };
                let ctx = usize::from(*t) + usize::from(*l);
                let nz = coefficients(br, &probas[2], ctx, q.uv, 0, block);
                *t = nz > 0;
                *l = nz > 0;
                any |= coded(nz, block[0]);
            }
        }
    }
    any
}

/// The decoded planes, padded to whole macroblocks.
struct Frame {
    y: Vec<u8>,
    u: Vec<u8>,
    v: Vec<u8>,
    y_stride: usize,
    uv_stride: usize,
    mb_w: usize,
}

impl Frame {
    /// Fill the work buffer's neighbour samples for macroblock (`mb_x`, `mb_y`).
    fn load_edges(&self, work: &mut [u8; WORK_SIZE], mb_x: usize, mb_y: usize) {
        let (ys, us) = (self.y_stride, self.uv_stride);
        let (x0, y0, cx0, cy0) = (mb_x * 16, mb_y * 16, mb_x * 8, mb_y * 8);
        if mb_y == 0 {
            work[Y_OFF - BPS - 1..Y_OFF - BPS + 20].fill(127);
            work[U_OFF - BPS - 1..U_OFF - BPS + 8].fill(127);
            work[V_OFF - BPS - 1..V_OFF - BPS + 8].fill(127);
        } else {
            let above = (y0 - 1) * ys;
            work[Y_OFF - BPS - 1] = if mb_x == 0 {
                129
            } else {
                self.y[above + x0 - 1]
            };
            work[Y_OFF - BPS..Y_OFF - BPS + 16]
                .copy_from_slice(&self.y[above + x0..above + x0 + 16]);
            if mb_x + 1 == self.mb_w {
                work[Y_OFF - BPS + 16..Y_OFF - BPS + 20].fill(self.y[above + x0 + 15]);
            } else {
                work[Y_OFF - BPS + 16..Y_OFF - BPS + 20]
                    .copy_from_slice(&self.y[above + x0 + 16..above + x0 + 20]);
            }
            let above = (cy0 - 1) * us;
            for (off, plane) in [(U_OFF, &self.u), (V_OFF, &self.v)] {
                work[off - BPS - 1] = if mb_x == 0 {
                    129
                } else {
                    plane[above + cx0 - 1]
                };
                work[off - BPS..off - BPS + 8]
                    .copy_from_slice(&plane[above + cx0..above + cx0 + 8]);
            }
        }
        // 4x4 blocks on the right edge use the macroblock's top-right samples.
        for row in [3, 7, 11] {
            work.copy_within(Y_OFF - BPS + 16..Y_OFF - BPS + 20, Y_OFF + row * BPS + 16);
        }
        for r in 0..16 {
            work[Y_OFF + r * BPS - 1] = if mb_x == 0 {
                129
            } else {
                self.y[(y0 + r) * ys + x0 - 1]
            };
        }
        for r in 0..8 {
            let i = (cy0 + r) * us + cx0;
            work[U_OFF + r * BPS - 1] = if mb_x == 0 { 129 } else { self.u[i - 1] };
            work[V_OFF + r * BPS - 1] = if mb_x == 0 { 129 } else { self.v[i - 1] };
        }
    }

    fn store(&mut self, work: &[u8; WORK_SIZE], mb_x: usize, mb_y: usize) {
        let (ys, us) = (self.y_stride, self.uv_stride);
        for r in 0..16 {
            let dst = (mb_y * 16 + r) * ys + mb_x * 16;
            self.y[dst..dst + 16].copy_from_slice(&work[Y_OFF + r * BPS..Y_OFF + r * BPS + 16]);
        }
        for r in 0..8 {
            let dst = (mb_y * 8 + r) * us + mb_x * 8;
            self.u[dst..dst + 8].copy_from_slice(&work[U_OFF + r * BPS..U_OFF + r * BPS + 8]);
            self.v[dst..dst + 8].copy_from_slice(&work[V_OFF + r * BPS..V_OFF + r * BPS + 8]);
        }
    }
}

/// The DC mode variant for a macroblock on the top or left frame edge.
const fn edge_mode(mode: u8, mb_x: usize, mb_y: usize) -> u8 {
    if mode != DC_PRED {
        return mode;
    }
    match (mb_x == 0, mb_y == 0) {
        (true, true) => DC_NO_TOP_LEFT,
        (true, false) => DC_NO_LEFT,
        (false, true) => DC_NO_TOP,
        (false, false) => DC_PRED,
    }
}

bmux_cpu_dispatch::dispatch! {
    tiers: [Avx2Fma, Sse41];
    fn reconstruct(
        work: &mut [u8; WORK_SIZE],
        modes: &Modes,
        coeffs: &[i16; 384],
        mb_x: usize,
        mb_y: usize,
    ) {
        let add = |work: &mut [u8; WORK_SIZE], block: usize, at: usize| {
            let c = &coeffs.as_chunks::<16>().0[block];
            if c.iter().any(|&v| v != 0) {
                idct::add_inverse_dct(c, work, at);
            }
        };
        if modes.is_i4x4 {
            for (n, &mode) in modes.luma.iter().enumerate() {
                let at = Y_OFF + (n / 4) * 4 * BPS + (n % 4) * 4;
                predict::predict4(work, at, mode);
                add(work, n, at);
            }
        } else {
            predict::predict_block(work, Y_OFF, 16, edge_mode(modes.luma[0], mb_x, mb_y));
            for n in 0..16 {
                add(work, n, Y_OFF + (n / 4) * 4 * BPS + (n % 4) * 4);
            }
        }
        let chroma = edge_mode(modes.chroma, mb_x, mb_y);
        for (off, base) in [(U_OFF, 16), (V_OFF, 20)] {
            predict::predict_block(work, off, 8, chroma);
            for n in 0..4 {
                add(work, base + n, off + (n / 2) * 4 * BPS + (n % 2) * 4);
            }
        }
    }
}

/// Decode a VP8 keyframe into `rgba` (its width x height RGBA pixels, alpha 255).
///
/// # Errors
/// Returns an error for malformed or truncated data.
pub(super) fn decode(data: &[u8], rgba: &mut [u8]) -> Result<(), String> {
    let (w, h) = dimensions(data)?;
    let partition_len = (super::le24(&data[..3]) >> 5) as usize;
    let rest = &data[10..];
    let first = rest
        .get(..partition_len)
        .ok_or("truncated VP8 first partition")?;
    let mut br = BoolDecoder::new(first);
    let (mut header, segments) = read_header(&mut br)?;
    let mut parts = partitions(&mut br, &rest[partition_len..])?;
    read_quant(&mut br, &mut header, &segments);
    let _refresh_probas = br.flag();
    read_probas(&mut br, &mut header);

    let (w, h) = (w as usize, h as usize);
    let (mb_w, mb_h) = (w.div_ceil(16), h.div_ceil(16));
    let mut frame = Frame {
        y: zeroed(mb_w * 16 * mb_h * 16)?,
        u: zeroed(mb_w * 8 * mb_h * 8)?,
        v: zeroed(mb_w * 8 * mb_h * 8)?,
        y_stride: mb_w * 16,
        uv_stride: mb_w * 8,
        mb_w,
    };
    let mut filters = zeroed::<FilterInfo>(mb_w * mb_h)?;
    let mut top_nz = vec![Nz::default(); mb_w];
    let mut top_modes = vec![0u8; mb_w * 4];
    let mut work = [0u8; WORK_SIZE];
    let mut coeffs = [0i16; 384];
    let part_mask = parts.len() - 1;
    for mb_y in 0..mb_h {
        let mut left_nz = Nz::default();
        let mut left_modes = [0u8; 4];
        let tokens = &mut parts[mb_y & part_mask];
        for mb_x in 0..mb_w {
            let modes = read_modes(
                &mut br,
                &header,
                &mut top_modes[mb_x * 4..mb_x * 4 + 4],
                &mut left_modes,
            );
            coeffs.fill(0);
            let coded = if modes.skip {
                left_nz = Nz {
                    dc: if modes.is_i4x4 { left_nz.dc } else { false },
                    ..Nz::default()
                };
                let top = &mut top_nz[mb_x];
                *top = Nz {
                    dc: if modes.is_i4x4 { top.dc } else { false },
                    ..Nz::default()
                };
                false
            } else {
                residuals(
                    tokens,
                    &header,
                    &modes,
                    &mut top_nz[mb_x],
                    &mut left_nz,
                    &mut coeffs,
                )
            };
            if tokens.eof() {
                return Err("truncated VP8 token partition".into());
            }
            let mut info = header.filters[modes.segment][usize::from(modes.is_i4x4)];
            info.inner |= coded;
            filters[mb_y * mb_w + mb_x] = info;
            frame.load_edges(&mut work, mb_x, mb_y);
            reconstruct(&mut work, &modes, &coeffs, mb_x, mb_y);
            frame.store(&work, mb_x, mb_y);
        }
        if br.eof() {
            return Err("truncated VP8 first partition".into());
        }
    }
    if header.filter_type > 0 {
        loop_filter(&mut frame, &filters, mb_h, header.filter_type == 1);
    }
    let planes = yuv::Planes {
        y: &frame.y,
        u: &frame.u,
        v: &frame.v,
        y_stride: frame.y_stride,
        uv_stride: frame.uv_stride,
    };
    yuv::to_rgba(&planes, w, h, rgba);
    Ok(())
}

fn loop_filter(frame: &mut Frame, filters: &[FilterInfo], mb_h: usize, simple: bool) {
    let (mb_w, ys, us) = (frame.mb_w, frame.y_stride, frame.uv_stride);
    for mb_y in 0..mb_h {
        for mb_x in 0..mb_w {
            let info = filters[mb_y * mb_w + mb_x];
            if info.limit == 0 {
                continue;
            }
            let y0 = mb_y * 16 * ys + mb_x * 16;
            if simple {
                let y = &mut frame.y;
                if mb_x > 0 {
                    filter::simple(y, y0, 1, ys, 16, info.limit + 4);
                }
                if info.inner {
                    for i in [4, 8, 12] {
                        filter::simple(y, y0 + i, 1, ys, 16, info.limit);
                    }
                }
                if mb_y > 0 {
                    filter::simple(y, y0, ys, 1, 16, info.limit + 4);
                }
                if info.inner {
                    for i in [4, 8, 12] {
                        filter::simple(y, y0 + i * ys, ys, 1, 16, info.limit);
                    }
                }
                continue;
            }
            let c0 = mb_y * 8 * us + mb_x * 8;
            let edge = Strength {
                thresh: info.limit + 4,
                interior: info.interior,
                hev_thresh: info.hev_thresh,
            };
            let inner = Strength {
                thresh: info.limit,
                ..edge
            };
            let Frame { y, u, v, .. } = frame;
            if mb_x > 0 {
                filter::normal(y, y0, (1, ys, 16), edge, true);
                filter::normal(u, c0, (1, us, 8), edge, true);
                filter::normal(v, c0, (1, us, 8), edge, true);
            }
            if info.inner {
                for i in [4, 8, 12] {
                    filter::normal(y, y0 + i, (1, ys, 16), inner, false);
                }
                filter::normal(u, c0 + 4, (1, us, 8), inner, false);
                filter::normal(v, c0 + 4, (1, us, 8), inner, false);
            }
            if mb_y > 0 {
                filter::normal(y, y0, (ys, 1, 16), edge, true);
                filter::normal(u, c0, (us, 1, 8), edge, true);
                filter::normal(v, c0, (us, 1, 8), edge, true);
            }
            if info.inner {
                for i in [4, 8, 12] {
                    filter::normal(y, y0 + i * ys, (ys, 1, 16), inner, false);
                }
                filter::normal(u, c0 + 4 * us, (us, 1, 8), inner, false);
                filter::normal(v, c0 + 4 * us, (us, 1, 8), inner, false);
            }
        }
    }
}
