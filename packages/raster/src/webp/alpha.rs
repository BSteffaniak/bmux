//! `ALPH` chunks: raw or VP8L-compressed alpha planes with spatial
//! prediction filters (WebP container specification, "Alpha").

use super::{Limits, lossless, zeroed};

/// Decode an `ALPH` payload into a `w` x `h` alpha plane.
///
/// # Errors
/// Returns an error for an invalid header or undecodable data.
pub(super) fn decode(data: &[u8], w: u32, h: u32, limits: Limits) -> Result<Vec<u8>, String> {
    let (&header, payload) = data.split_first().ok_or("empty ALPH chunk")?;
    if payload.is_empty() {
        return Err("empty ALPH chunk".into());
    }
    let method = header & 3;
    let filter = (header >> 2) & 3;
    let preprocessing = (header >> 4) & 3;
    if method > 1 || preprocessing > 1 || header >> 6 != 0 {
        return Err("invalid ALPH header".into());
    }
    let (width, len) = (w as usize, w as usize * h as usize);
    let mut alpha = if method == 0 {
        let raw = payload.get(..len).ok_or("truncated ALPH data")?;
        let mut alpha = zeroed::<u8>(len)?;
        alpha.copy_from_slice(raw);
        alpha
    } else {
        let argb = lossless::decode_headerless(payload, w, h, limits)?;
        argb.iter().map(|&p| (p >> 8) as u8).collect()
    };
    // The level-reduction pre-processing hint needs no work to decode.
    unfilter(&mut alpha, width, filter);
    Ok(alpha)
}

/// Undo a horizontal (1), vertical (2) or gradient (3) prediction filter in place.
fn unfilter(alpha: &mut [u8], width: usize, filter: u8) {
    if filter == 0 || alpha.is_empty() {
        return;
    }
    // The first row is predicted from the left, starting from zero.
    let mut left = 0u8;
    for a in &mut alpha[..width] {
        *a = a.wrapping_add(left);
        left = *a;
    }
    for row in width..alpha.len() / width * width {
        let x = row % width;
        let top = alpha[row - width];
        let pred = match (filter, x) {
            // Each row's first pixel is predicted from above.
            (_, 0) | (2, _) => top,
            (1, _) => alpha[row - 1],
            _ => {
                let gradient =
                    i32::from(alpha[row - 1]) + i32::from(top) - i32::from(alpha[row - width - 1]);
                gradient.clamp(0, 255) as u8
            }
        };
        alpha[row] = alpha[row].wrapping_add(pred);
    }
}
