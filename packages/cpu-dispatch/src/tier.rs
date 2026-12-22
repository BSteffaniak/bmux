//! The instruction tiers a kernel can be compiled for, and sets of them.

use std::fmt;

/// A set of CPU features kernels are compiled for.
///
/// The order is the preference order within an architecture: a limit of one tier allows it and
/// those before it. It is not a claim that a later tier has every feature of an earlier one.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[non_exhaustive]
#[repr(u8)]
pub enum Tier {
    /// What every CPU of the target has: SSE2 on `x86_64`; NEON, fused multiply-add included,
    /// on `aarch64`.
    Portable,
    /// `x86_64` with SSSE3 (byte shuffles).
    Ssse3,
    /// `x86_64` with SSE4.1 and SSSE3 (rounding, blends, 32-bit multiplies).
    Sse41,
    /// `x86_64` with PCLMULQDQ, SSE4.1 and SSSE3 (carry-less multiplication, for CRCs).
    Pclmul,
    /// `x86_64` with AVX2, FMA, BMI1, BMI2, LZCNT and POPCNT, which arrived together (Haswell).
    Avx2Fma,
    /// `aarch64` with NEON. Every such CPU has it, so it is only for hand-written versions:
    /// compiling a kernel's own body for it gives the portable version again.
    Neon,
    /// `aarch64` with the CRC-32 instructions.
    Crc,
    /// `aarch64` with PMULL (carry-less multiplication, part of Rust's `aes` feature).
    Pmull,
    /// `aarch64` with the integer dot product instructions.
    DotProd,
}

/// Each tier's architecture and CPU features. Detection and [`dispatch!`](crate::dispatch)'s
/// `#[target_feature]` attributes both read this table, so no tier is entered on a CPU lacking
/// a feature its code was compiled for.
///
/// Expands `[next!] [prefix...] Tier rest...` to
/// `next! { prefix... "arch" ["feature" ...] Tier rest... }`.
#[doc(hidden)]
#[macro_export]
macro_rules! __tier_features {
    ([$($next:tt)*] [$($prefix:tt)*] Ssse3 $($rest:tt)*) => {
        $($next)* { $($prefix)* "x86_64" ["ssse3"] Ssse3 $($rest)* }
    };
    ([$($next:tt)*] [$($prefix:tt)*] Sse41 $($rest:tt)*) => {
        $($next)* { $($prefix)* "x86_64" ["sse4.1" "ssse3"] Sse41 $($rest)* }
    };
    ([$($next:tt)*] [$($prefix:tt)*] Pclmul $($rest:tt)*) => {
        $($next)* { $($prefix)* "x86_64" ["pclmulqdq" "sse4.1" "ssse3"] Pclmul $($rest)* }
    };
    ([$($next:tt)*] [$($prefix:tt)*] Avx2Fma $($rest:tt)*) => {
        $($next)* { $($prefix)* "x86_64" ["avx2" "fma" "bmi1" "bmi2" "lzcnt" "popcnt"] Avx2Fma $($rest)* }
    };
    ([$($next:tt)*] [$($prefix:tt)*] Neon $($rest:tt)*) => {
        $($next)* { $($prefix)* "aarch64" ["neon"] Neon $($rest)* }
    };
    ([$($next:tt)*] [$($prefix:tt)*] Crc $($rest:tt)*) => {
        $($next)* { $($prefix)* "aarch64" ["neon" "crc"] Crc $($rest)* }
    };
    ([$($next:tt)*] [$($prefix:tt)*] Pmull $($rest:tt)*) => {
        $($next)* { $($prefix)* "aarch64" ["neon" "aes"] Pmull $($rest)* }
    };
    ([$($next:tt)*] [$($prefix:tt)*] DotProd $($rest:tt)*) => {
        $($next)* { $($prefix)* "aarch64" ["neon" "dotprod"] DotProd $($rest)* }
    };
    ([$($next:tt)*] [$($prefix:tt)*] $other:ident $($rest:tt)*) => {
        compile_error!(concat!(
            "`", stringify!($other), "` is not a tier a kernel can list: use Ssse3, Sse41, ",
            "Pclmul, Avx2Fma, Neon, Crc, Pmull or DotProd (the portable version is implied)"
        ));
    };
}

impl Tier {
    /// Every tier of every architecture, in order.
    pub const ALL: [Self; 9] = [
        Self::Portable,
        Self::Ssse3,
        Self::Sse41,
        Self::Pclmul,
        Self::Avx2Fma,
        Self::Neon,
        Self::Crc,
        Self::Pmull,
        Self::DotProd,
    ];

    /// Its name, as [`Limit`](crate::Limit) parses it and telemetry shows it.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Portable => "portable",
            Self::Ssse3 => "ssse3",
            Self::Sse41 => "sse41",
            Self::Pclmul => "pclmul",
            Self::Avx2Fma => "avx2",
            Self::Neon => "neon",
            Self::Crc => "crc",
            Self::Pmull => "pmull",
            Self::DotProd => "dotprod",
        }
    }

    /// Whether this build's architecture has the tier (its CPU may still lack it).
    #[must_use]
    pub const fn is_native(self) -> bool {
        match self {
            Self::Portable => true,
            Self::Ssse3 | Self::Sse41 | Self::Pclmul | Self::Avx2Fma => {
                cfg!(target_arch = "x86_64")
            }
            Self::Neon | Self::Crc | Self::Pmull | Self::DotProd => {
                cfg!(target_arch = "aarch64")
            }
        }
    }
}

impl fmt::Display for Tier {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.pad(self.name())
    }
}

/// A set of tiers. [`Tier::Portable`] is always in it.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct Tiers(u16);

impl Tiers {
    /// Only [`Tier::Portable`].
    pub const PORTABLE: Self = Self(1);

    /// `tier` and [`Tier::Portable`].
    #[must_use]
    pub const fn only(tier: Tier) -> Self {
        Self::PORTABLE.with(tier)
    }

    /// These tiers and `tier`.
    #[must_use]
    pub const fn with(self, tier: Tier) -> Self {
        Self(self.0 | 1 << tier as u8)
    }

    /// Whether `tier` is one of these.
    #[inline]
    #[must_use]
    pub const fn contains(self, tier: Tier) -> bool {
        self.0 & (1 << tier as u8) != 0
    }

    /// The tiers in both sets.
    #[must_use]
    pub const fn intersection(self, other: Self) -> Self {
        Self(self.0 & other.0)
    }

    /// The most preferred tier.
    #[must_use]
    pub fn best(self) -> Tier {
        self.iter().last().unwrap_or(Tier::Portable)
    }

    /// The tiers in order, [`Tier::Portable`] first.
    pub fn iter(self) -> impl Iterator<Item = Tier> {
        Tier::ALL
            .into_iter()
            .filter(move |tier| self.contains(*tier))
    }

    /// The tiers this CPU has.
    #[cfg(not(any(feature = "force-portable", feature = "simulator")))]
    pub(crate) fn detect() -> Self {
        // Unchanged on architectures without tiers.
        #[allow(unused_mut)]
        let mut tiers = Self::PORTABLE;
        macro_rules! detect {
            ($arch:tt [$($feature:tt)*] $tier:ident $is_detected:ident) => {
                #[cfg(target_arch = $arch)]
                if true $(&& std::arch::$is_detected!($feature))* {
                    tiers = tiers.with(Tier::$tier);
                }
            };
        }
        crate::__tier_features!([detect!] [] Ssse3 is_x86_feature_detected);
        crate::__tier_features!([detect!] [] Sse41 is_x86_feature_detected);
        crate::__tier_features!([detect!] [] Pclmul is_x86_feature_detected);
        crate::__tier_features!([detect!] [] Avx2Fma is_x86_feature_detected);
        crate::__tier_features!([detect!] [] Neon is_aarch64_feature_detected);
        crate::__tier_features!([detect!] [] Crc is_aarch64_feature_detected);
        crate::__tier_features!([detect!] [] Pmull is_aarch64_feature_detected);
        crate::__tier_features!([detect!] [] DotProd is_aarch64_feature_detected);
        tiers
    }
}

impl fmt::Debug for Tiers {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_set().entries(self.iter()).finish()
    }
}

/// The names in order, separated by spaces.
impl fmt::Display for Tiers {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (index, tier) in self.iter().enumerate() {
            if index > 0 {
                f.write_str(" ")?;
            }
            f.write_str(tier.name())?;
        }
        Ok(())
    }
}
