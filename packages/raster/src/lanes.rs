//! Small matrices of vector lanes, for the codecs' transforms.

/// Transpose four rows of four, in the interleaving steps vector units provide.
#[inline(always)]
pub(crate) fn transpose4(a: [i32; 4], b: [i32; 4], c: [i32; 4], d: [i32; 4]) -> [[i32; 4]; 4] {
    let ab_even = [a[0], b[0], a[2], b[2]];
    let ab_odd = [a[1], b[1], a[3], b[3]];
    let cd_even = [c[0], d[0], c[2], d[2]];
    let cd_odd = [c[1], d[1], c[3], d[3]];
    [
        [ab_even[0], ab_even[1], cd_even[0], cd_even[1]],
        [ab_odd[0], ab_odd[1], cd_odd[0], cd_odd[1]],
        [ab_even[2], ab_even[3], cd_even[2], cd_even[3]],
        [ab_odd[2], ab_odd[3], cd_odd[2], cd_odd[3]],
    ]
}
