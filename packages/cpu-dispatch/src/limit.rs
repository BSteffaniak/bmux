//! How much of what the CPU offers may be used.

use std::fmt;
use std::str::FromStr;

use crate::{Tier, Tiers};

/// An upper bound on the tiers kernels may use.
///
/// Parsed from (and shown as) `auto`, `portable` (or `off`), or a tier's name: `ssse3`, `sse41`,
/// `pclmul`, `avx2`, `neon`, `crc`, `pmull`, `dotprod`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Limit {
    /// Everything the CPU has.
    #[default]
    Auto,
    /// This tier and those before it. A tier of another architecture allows only the portable
    /// version here, so one setting shared between machines never means more than it says.
    UpTo(Tier),
}

impl Limit {
    /// Only the portable version.
    pub const OFF: Self = Self::UpTo(Tier::Portable);

    /// The tiers it allows out of `tiers`.
    #[must_use]
    pub fn apply(self, tiers: Tiers) -> Tiers {
        match self {
            Self::Auto => tiers,
            Self::UpTo(limit) if limit.is_native() => tiers
                .iter()
                .filter(|tier| *tier <= limit)
                .fold(Tiers::PORTABLE, Tiers::with),
            Self::UpTo(_) => Tiers::PORTABLE,
        }
    }
}

impl fmt::Display for Limit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Auto => f.pad("auto"),
            Self::UpTo(tier) => tier.fmt(f),
        }
    }
}

/// A text that names no [`Limit`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParseLimitError(String);

impl fmt::Display for ParseLimitError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "unknown SIMD level {:?}: expected auto, off", self.0)?;
        for tier in Tier::ALL {
            write!(f, ", {tier}")?;
        }
        Ok(())
    }
}

impl std::error::Error for ParseLimitError {}

impl FromStr for Limit {
    type Err = ParseLimitError;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let name = text.trim().to_ascii_lowercase();
        match name.as_str() {
            "auto" => return Ok(Self::Auto),
            "off" => return Ok(Self::OFF),
            "sse4.1" => return Ok(Self::UpTo(Tier::Sse41)),
            _ => {}
        }
        Tier::ALL
            .into_iter()
            .find(|tier| tier.name() == name)
            .map(Self::UpTo)
            .ok_or_else(|| ParseLimitError(text.to_owned()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn limits_round_trip_through_their_names() {
        for limit in Tier::ALL.map(Limit::UpTo).into_iter().chain([Limit::Auto]) {
            assert_eq!(limit.to_string().parse(), Ok(limit));
        }
        assert_eq!("off".parse(), Ok(Limit::OFF));
        assert_eq!(" SSE4.1 ".parse(), Ok(Limit::UpTo(Tier::Sse41)));
        let error = "avx9".parse::<Limit>().unwrap_err().to_string();
        assert!(
            error.contains("\"avx9\"") && error.contains("avx2"),
            "{error}"
        );
    }

    #[test]
    fn a_limit_allows_its_tier_and_those_before_it() {
        let all = Tier::ALL.into_iter().fold(Tiers::PORTABLE, Tiers::with);
        assert_eq!(Limit::Auto.apply(all), all);
        assert_eq!(Limit::OFF.apply(all), Tiers::PORTABLE);
        #[cfg(target_arch = "x86_64")]
        {
            let up_to = |tier| Limit::UpTo(tier).apply(all).to_string();
            assert_eq!(up_to(Tier::Sse41), "portable ssse3 sse41");
            assert_eq!(up_to(Tier::Avx2Fma), "portable ssse3 sse41 pclmul avx2");
            assert_eq!(up_to(Tier::Neon), "portable");
            // Only what the CPU has.
            assert_eq!(
                Limit::UpTo(Tier::Avx2Fma).apply(Tiers::only(Tier::Ssse3)),
                Tiers::only(Tier::Ssse3)
            );
        }
        #[cfg(target_arch = "aarch64")]
        assert_eq!(
            Limit::UpTo(Tier::Avx2Fma).apply(Tiers::only(Tier::Neon)),
            Tiers::PORTABLE
        );
    }
}
