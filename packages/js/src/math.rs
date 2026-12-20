//! Floating-point math used by `Math` and `**`.
//!
//! These delegate to the Rust standard library today; keeping them behind one module lets a
//! fully owned, bit-reproducible implementation (fdlibm-style) replace them without touching
//! callers.

/// `x ** y` with ECMAScript special cases handled by the caller.
#[must_use]
pub fn pow(x: f64, y: f64) -> f64 {
    x.powf(y)
}

macro_rules! unary {
    ($($name:ident),*) => {
        $(
            #[doc = concat!("`Math.", stringify!($name), "`.")]
            #[must_use]
            pub fn $name(x: f64) -> f64 {
                x.$name()
            }
        )*
    };
}

unary!(
    sin, cos, tan, asin, acos, atan, sinh, cosh, tanh, asinh, acosh, atanh, exp, exp_m1, ln, ln_1p,
    log10, log2, cbrt, sqrt
);

/// `Math.atan2`.
#[must_use]
pub fn atan2(y: f64, x: f64) -> f64 {
    y.atan2(x)
}

/// `Math.hypot` for two values (scaled to avoid overflow).
#[must_use]
pub fn hypot(x: f64, y: f64) -> f64 {
    x.hypot(y)
}
