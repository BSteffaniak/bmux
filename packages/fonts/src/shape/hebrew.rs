//! Hebrew: presentation-form composition for fonts without `GPOS` mark positioning, and
//! the patah / qamats + sheva / hiriq + meteg mark order.

use super::buffer::{Info, merge_clusters};

/// Hebrew presentation forms for base + mark pairs (used only when the font has no `GPOS`
/// `mark` feature and the Unicode composition fails).
#[must_use]
pub fn compose(a: u32, b: u32) -> Option<u32> {
    const DAGESH_FORMS: [u32; 0x05EA - 0x05D0 + 1] = [
        0xFB30, 0xFB31, 0xFB32, 0xFB33, 0xFB34, 0xFB35, 0xFB36, 0x0000, 0xFB38, 0xFB39, 0xFB3A,
        0xFB3B, 0xFB3C, 0x0000, 0xFB3E, 0x0000, 0xFB40, 0xFB41, 0x0000, 0xFB43, 0xFB44, 0x0000,
        0xFB46, 0xFB47, 0xFB48, 0xFB49, 0xFB4A,
    ];
    let ab = match (b, a) {
        (0x05B4, 0x05D9) => 0xFB1D,
        (0x05B7, 0x05F2) => 0xFB1F,
        (0x05B7, 0x05D0) => 0xFB2E,
        (0x05B8, 0x05D0) => 0xFB2F,
        (0x05B9, 0x05D5) => 0xFB4B,
        (0x05BC, 0x05D0..=0x05EA) => DAGESH_FORMS[(a - 0x05D0) as usize],
        (0x05BC, 0xFB2A) | (0x05C1, 0xFB49) => 0xFB2C,
        (0x05BC, 0xFB2B) | (0x05C2, 0xFB49) => 0xFB2D,
        (0x05BF, 0x05D1) => 0xFB4C,
        (0x05BF, 0x05DB) => 0xFB4D,
        (0x05BF, 0x05E4) => 0xFB4E,
        (0x05C1, 0x05E9) => 0xFB2A,
        (0x05C2, 0x05E9) => 0xFB2B,
        _ => 0,
    };
    (ab != 0).then_some(ab)
}

/// Keep meteg (or a below mark) between patah / qamats and a following sheva / hiriq as
/// fonts expect: swap the last two of such a triple.
pub fn reorder_marks(info: &mut [Info], start: usize, end: usize) {
    const PATAH: u8 = 20; // modified class of ccc 17
    const QAMATS: u8 = 21; // ccc 18
    const SHEVA: u8 = 22; // ccc 10
    const HIRIQ: u8 = 23; // ccc 14
    const METEG: u8 = 25; // ccc 22
    const BELOW: u8 = 220;
    for i in start + 2..end {
        let (c0, c1, c2) = (info[i - 2].ccc, info[i - 1].ccc, info[i].ccc);
        if (c0 == PATAH || c0 == QAMATS)
            && (c1 == SHEVA || c1 == HIRIQ)
            && (c2 == METEG || c2 == BELOW)
        {
            merge_clusters(info, i - 1, i + 1);
            info.swap(i - 1, i);
            break;
        }
    }
}
