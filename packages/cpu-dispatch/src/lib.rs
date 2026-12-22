//! Runtime selection of SIMD kernels by CPU feature, with a portable fallback.
//!
//! [`dispatch!`] declares a kernel: an ordinary safe function whose body is compiled once for
//! every CPU and once more for each instruction tier it lists, or replaced on a tier by a
//! hand-written version. A call picks the first listed tier that [`active`] allows. That costs a
//! thread-local and a static read, so a kernel should do a row, a tile or a buffer per call,
//! not a pixel.
//!
//! ```
//! bmux_cpu_dispatch::dispatch! {
//!     tiers: [Avx2Fma];
//!     /// Mix every channel of a row toward `target`.
//!     fn mix_row(row: &mut [f32], target: f32, amount: f32) {
//!         for channel in row {
//!             *channel = (target - *channel).mul_add(amount, *channel);
//!         }
//!     }
//! }
//!
//! let mut row = [0.0, 50.0, 100.0];
//! mix_row(&mut row, 100.0, 0.5);
//! assert_eq!(row, [50.0, 75.0, 100.0]);
//! ```
//!
//! # Every tier gives the same bits
//!
//! Which tier runs must never show in a result: hosts differ, and simulations and
//! `force-portable` builds always run the portable version. Compiling one body for more
//! features keeps this by itself (Rust never contracts or reassociates float arithmetic;
//! `mul_add` is fused in every tier). Hand-written tiers must be proved equal with
//! [`testing::assert_tiers_equal`].
//!
//! # Using less than the CPU offers
//!
//! In order of precedence:
//!
//! 1. the `force-portable` and `simulator` features: always portable;
//! 2. the environment variable `BMUX_CPU_TIER` ([`ENV_VAR`]), read once: replaces the process's
//!    limit and caps every scoped one;
//! 3. [`with_limit`]: one closure on one thread, for a consumer with a setting of its own;
//! 4. [`set_process_limit`]: once per process, before its first kernel runs;
//! 5. otherwise, everything the CPU has.
//!
//! These settings are statics of this crate. A plugin loaded as a dynamic library links its own
//! copy, which sees the environment variable but not the host's [`set_process_limit`].

#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

mod dispatch;
mod limit;
mod select;
pub mod testing;
mod tier;

pub use limit::{Limit, ParseLimitError};
pub use select::{
    ENV_VAR, ProcessLimitError, Selection, Source, active, selection, set_process_limit, tier_name,
    with_limit,
};
pub use tier::{Tier, Tiers};
