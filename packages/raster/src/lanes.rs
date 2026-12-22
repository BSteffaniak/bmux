//! Arithmetic that vectorizes on every CPU, inlined into the kernels that need it.

/// Transpose four rows of four, in the interleaving steps vector units provide.
#[cfg(any(feature = "jpeg", feature = "webp"))]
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

/// 2^23: the numbers from here to twice this are the whole ones, an `f32`'s last bits.
const WHOLE: f32 = 8_388_608.0;

/// A value below 2^23 rounded to an integer, halves up; 0 for less than nothing and for NaN.
///
/// This is `round` for them without its library call on the oldest CPUs, and without the checks of
/// a cast to an integer, which keep loops from vectorizing.
#[inline(always)]
#[must_use]
pub fn round_positive(v: f32) -> i32 {
    let v = v.max(0.0);
    // The addition rounds halves to even.
    let sum = v + WHOLE;
    let rounded_down = v - (sum - WHOLE) == 0.5;
    (sum.to_bits() - WHOLE.to_bits()).cast_signed() + i32::from(rounded_down)
}

/// A value from 0 to below 2^23 without its fraction.
#[inline(always)]
#[cfg(feature = "vector")]
pub(crate) fn floor_positive(v: f32) -> f32 {
    let nearest = (v + WHOLE) - WHOLE;
    nearest - if nearest > v { 1.0 } else { 0.0 }
}

/// A whole value from 0 to 255 as a byte.
#[inline(always)]
#[cfg(feature = "vector")]
pub(crate) fn whole_byte(v: f32) -> u8 {
    (v + WHOLE).to_bits() as u8
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rounding_matches_round() {
        for v in (0..=1020).map(|i| i as f32 / 4.) {
            for v in [v.next_down().max(0.), v, v.next_up()] {
                assert_eq!(round_positive(v), v.round() as i32, "{v}");
            }
        }
        for v in [f32::NAN, -0.0, -0.7, -300.0] {
            assert_eq!(round_positive(v), 0);
        }
        assert_eq!(round_positive(8_388_607.0), 8_388_607);
    }

    #[cfg(feature = "vector")]
    #[test]
    fn whole_parts_match_floor() {
        for v in (0..=1020).map(|i| i as f32 / 4.) {
            for v in [v.next_down().max(0.), v, v.next_up()] {
                assert_eq!(floor_positive(v), v.floor(), "{v}");
            }
            assert_eq!(whole_byte(v.floor()), v as u8);
        }
    }
}
