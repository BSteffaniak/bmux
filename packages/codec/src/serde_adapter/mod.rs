// The serialization engine behind the format modules below; `serde` alone builds none of them.
#[cfg(any(feature = "positional", feature = "stable", feature = "typed-stable"))]
mod de;
#[cfg(any(feature = "positional", feature = "stable", feature = "typed-stable"))]
mod ser;

pub mod flatten;

#[cfg(feature = "positional")]
pub mod positional;
#[cfg(feature = "stable")]
pub mod stable;
#[cfg(feature = "typed-stable")]
pub mod typed_stable;

pub mod decimal_u128;
pub mod serde_bytes_vec;

// For the crate's own suite, which builds with every default format.
#[cfg(all(
    test,
    feature = "stable",
    feature = "positional",
    feature = "typed-stable"
))]
pub(crate) const fn de_max_depth() -> usize {
    de::MAX_DEPTH
}
