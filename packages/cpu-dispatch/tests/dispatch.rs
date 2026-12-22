//! Kernels of the shapes `dispatch!` is for, on every tier the host can run.

#![warn(clippy::all, clippy::pedantic, clippy::nursery)]

use std::fmt::Debug;

use bmux_cpu_dispatch::testing::{assert_tiers_equal, for_each_tier};
use bmux_cpu_dispatch::{Limit, Tier, Tiers, active, dispatch, with_limit};

dispatch! {
    tiers: [];
    fn no_tiers(value: u8) -> u8 {
        value + 1
    }
}

dispatch! {
    tiers: [Avx2Fma, Sse41, Neon];
    /// No output, no generics, several `&mut` outputs of different types and lifetimes.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn fog_row(
        color: &mut [[u8; 3]],
        covered: &mut u64,
        depth: &[f64],
        sky: [f64; 3],
        density: f64,
    ) {
        for (color, &inverse) in color.iter_mut().zip(depth) {
            if inverse <= 0.0 {
                continue;
            }
            let amount = (density / inverse).clamp(0.0, 1.0);
            for (channel, sky) in color.iter_mut().zip(sky) {
                let base = f64::from(*channel);
                #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                let mixed = (sky - base).mul_add(amount, base).round() as u8;
                *channel = mixed;
            }
            *covered += 1;
        }
    }
}

trait Shade {
    fn shade(&self, x: usize) -> f64;
}

impl<F: Fn(usize) -> f64> Shade for F {
    fn shade(&self, x: usize) -> f64 {
        self(x)
    }
}

dispatch! {
    tiers: [Avx2Fma];
    /// Everything generic: a named lifetime in the output, bounds with nested brackets and
    /// arrows, a constant only the type parameters mention, and a `where` clause.
    fn longest_run<'a, 'b: 'a, T: PartialEq<T>, U: Into<Option<Box<T>>>, F: Fn(&T) -> bool, const LANES: usize>(
        rows: &'b [Vec<T>],
        scratch: &'a mut Vec<[usize; LANES]>,
        fallback: U,
        keep: F,
    ) -> Option<(&'a [T], &'a [usize; LANES])>
    where
        for<'x> &'x T: Debug,
    {
        scratch.push([fallback.into().map_or(0, |_| rows.len()); LANES]);
        let longest = rows
            .iter()
            .filter(|row| row.iter().all(&keep))
            .max_by_key(|row| row.len())?;
        Some((longest, scratch.last()?))
    }
}

dispatch! {
    tiers: [Avx2Fma];
    /// A constant no argument gives.
    fn sum_lanes<const LANES: usize>(values: &[u32]) -> u32 {
        let mut sums = [0_u32; LANES];
        for chunk in values.chunks(LANES) {
            for (sum, value) in sums.iter_mut().zip(chunk) {
                *sum = sum.wrapping_add(*value);
            }
        }
        sums.into_iter().fold(0, u32::wrapping_add)
    }
}

dispatch! {
    tiers: [Avx2Fma];
    fn shade_row(out: &mut [f64], shade: &dyn Shade, scale: impl Fn(f64) -> f64) -> f64 {
        let mut total = 0.0;
        for (x, value) in out.iter_mut().enumerate() {
            *value = scale(shade.shade(x));
            total += *value;
        }
        total
    }
}

/// Hand-written versions that say which tier reached them.
#[cfg(target_arch = "x86_64")]
mod hardware {
    use super::Tier;

    #[target_feature(enable = "avx2,fma,bmi1,bmi2,lzcnt,popcnt")]
    pub const fn avx2() -> Tier {
        Tier::Avx2Fma
    }
    #[target_feature(enable = "pclmulqdq,sse4.1,ssse3")]
    pub const fn pclmul() -> Tier {
        Tier::Pclmul
    }
    #[target_feature(enable = "sse4.1,ssse3")]
    pub const fn sse41() -> Tier {
        Tier::Sse41
    }
    #[target_feature(enable = "ssse3")]
    pub const fn ssse3() -> Tier {
        Tier::Ssse3
    }
}

#[cfg(target_arch = "aarch64")]
mod hardware {
    use super::Tier;

    #[target_feature(enable = "neon")]
    pub const fn neon() -> Tier {
        Tier::Neon
    }
    #[target_feature(enable = "neon,crc")]
    pub const fn crc() -> Tier {
        Tier::Crc
    }
    #[target_feature(enable = "neon,aes")]
    pub const fn pmull() -> Tier {
        Tier::Pmull
    }
    #[target_feature(enable = "neon,dotprod")]
    pub const fn dotprod() -> Tier {
        Tier::DotProd
    }
}

dispatch! {
    tiers: [
        DotProd = hardware::dotprod,
        Pmull = hardware::pmull,
        Crc = hardware::crc,
        Neon = hardware::neon,
        Avx2Fma = hardware::avx2,
        Pclmul = hardware::pclmul,
        Sse41 = hardware::sse41,
        Ssse3 = hardware::ssse3,
    ];
    fn reached() -> Tier {
        Tier::Portable
    }
}

#[test]
fn a_kernel_runs_the_active_tier() {
    for_each_tier(|tier| assert_eq!(reached(), tier));
    assert_eq!(reached(), active().best());
    assert_eq!(with_limit(Limit::OFF, reached), Tier::Portable);
    assert_eq!(no_tiers(1), 2);
}

#[cfg(target_arch = "x86_64")]
#[test]
fn a_limit_falls_back_to_the_next_listed_tier() {
    let up_to = |tier| with_limit(Limit::UpTo(tier), reached);
    if with_limit(Limit::Auto, active).contains(Tier::Avx2Fma) {
        assert_eq!(up_to(Tier::Avx2Fma), Tier::Avx2Fma);
        assert_eq!(up_to(Tier::Sse41), Tier::Sse41);
        assert_eq!(up_to(Tier::Ssse3), Tier::Ssse3);
    }
    assert_eq!(up_to(Tier::Neon), Tier::Portable);
}

#[test]
fn every_tier_gives_the_same_bits() {
    let color: Vec<[u8; 3]> = (0..=255_u8)
        .map(|value| [value, value.wrapping_mul(7), value.wrapping_mul(31)])
        .collect();
    let depth: Vec<f64> = (0..256).map(|x| f64::from(x % 37) * 0.013).collect();
    assert_tiers_equal(
        |density| {
            let (mut color, mut covered) = (color.clone(), 0);
            fog_row(
                &mut color,
                &mut covered,
                &depth,
                [120.3, 160.7, 201.1],
                *density,
            );
            (color, covered)
        },
        [0.0, 0.001, 0.02, 1.0 / 3.0, f64::NAN],
    );
    assert_tiers_equal(
        |scale| {
            let mut out = [0.0; 33];
            #[allow(clippy::cast_precision_loss)]
            let total = shade_row(&mut out, &|x: usize| x as f64 / 7.0, |value| {
                value.mul_add(*scale, 0.1)
            });
            (out.map(f64::to_bits), total.to_bits())
        },
        [0.1, 1e300, f64::INFINITY],
    );
    let values: Vec<u32> = (0..1000_u32).map(|x| x.wrapping_mul(0x9e37_79b9)).collect();
    assert_tiers_equal(
        |()| (sum_lanes::<8>(&values), sum_lanes::<3>(&values)),
        [()],
    );
}

#[test]
fn generic_kernels_borrow_from_their_arguments() {
    #[derive(Clone, Debug, PartialEq, Eq)]
    struct Item(u8);
    let rows = [vec![Item(1)], vec![Item(2), Item(3)], vec![Item(9); 5]];
    for_each_tier(|tier| {
        let mut scratch: Vec<[usize; 2]> = Vec::new();
        let (run, counts) =
            longest_run(&rows, &mut scratch, Box::new(Item(0)), |item| item.0 < 9).unwrap();
        assert_eq!((run, *counts), (&rows[1][..], [3, 3]), "{tier}");
    });
}

#[test]
fn the_portable_version_is_always_in_the_set() {
    assert!(active().contains(Tier::Portable));
    assert!(Tiers::PORTABLE.iter().eq([Tier::Portable]));
}

/// What a tier gains on fog-like arithmetic, and what a dispatched call costs:
/// `cargo test --release -p bmux_cpu_dispatch --test dispatch -- --ignored --nocapture bench`.
#[cfg(not(feature = "simulator"))]
#[test]
#[ignore = "benchmark"]
fn bench_dispatch() {
    use bmux_cpu_dispatch::testing::report_throughput;
    use std::hint::black_box;

    let mut color = vec![[10_u8, 100, 200]; 1 << 16];
    let depth: Vec<f64> = (0_u32..1 << 16).map(|x| f64::from(x % 97 + 1)).collect();
    for_each_tier(|_| {
        report_throughput("fog row of 64Ki pixels", color.len() * 3, || {
            fog_row(&mut color, &mut 0, &depth, [120.0, 160.0, 200.0], 0.5);
        });
    });
    report_throughput(
        "1Mi calls of an empty kernel (bytes = calls)",
        1 << 20,
        || {
            for _ in 0..1 << 20 {
                black_box(reached());
            }
        },
    );
}
