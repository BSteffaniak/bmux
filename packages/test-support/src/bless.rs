//! The repository-wide switch for regenerating golden files.

/// Set to `1` to rewrite golden files (wire fixtures, traces and other
/// checked-in expected outputs) from the current code instead of checking them.
pub const BLESS_ENV: &str = "BMUX_BLESS";

/// Whether this run regenerates golden files ([`BLESS_ENV`] set and not `0`).
#[must_use]
pub fn blessing() -> bool {
    std::env::var(BLESS_ENV).is_ok_and(|value| value != "0")
}
