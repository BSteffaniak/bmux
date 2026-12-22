//! The [`dispatch!`](crate::dispatch) macro.

/// Declare a kernel compiled for several instruction [tiers](crate::Tier).
///
/// ```text
/// dispatch! {
///     tiers: [TIER, TIER = path::to::hand_written, ...];
///     #[attributes]
///     pub fn name<generics>(argument: Type, ...) -> Output where ... { body }
/// }
/// ```
///
/// The result is an ordinary safe function `name`. Each call runs the first listed tier that is
/// [active](crate::active), so list the fastest first; with none active it runs `body` as
/// compiled for every CPU.
///
/// - A tier listed alone runs `body`, compiled again with the tier's features.
/// - `TIER = path` runs another function there instead, with the same arguments: a safe
///   `#[target_feature(enable = ...)]` function written with the tier's intrinsics. The compiler
///   checks that the tier has every feature it needs. The path is only looked up on the tier's
///   architecture, so its module can be `#[cfg]`ed to it.
///
/// Generics, lifetimes, `impl Trait` and `where` clauses work as in any function. Arguments are
/// plain names (no patterns, no `self`): bind parts of a structure in the body, and give a
/// method's fields to a free kernel.
///
/// # Helpers
///
/// Closures written in `body` are compiled with it. A function that `body` calls keeps the
/// features it was compiled with unless it is inlined, and a call to it per pixel undoes the
/// gain: mark every helper of the hot loop `#[inline(always)]`, functions taking a closure
/// included. That covers `f64::mul_add`, which without the FMA feature is a library call.
///
/// The kernel itself cannot be `#[inline(always)]`.
///
/// # Examples
///
/// One body for every tier, over the slices of a row:
///
/// ```
/// bmux_cpu_dispatch::dispatch! {
///     tiers: [Avx2Fma, Sse41];
///     /// Write `value` where `keep` says so and it is nearer. Returns the pixels written.
///     fn fill_row<T: Copy, F: Fn(usize) -> bool>(
///         color: &mut [T],
///         depth: &mut [f64],
///         value: (T, f64),
///         keep: F,
///     ) -> u64 {
///         let mut written = 0;
///         for (x, (color, depth)) in color.iter_mut().zip(depth).enumerate() {
///             if value.1 > *depth && keep(x) {
///                 (*color, *depth) = value;
///                 written += 1;
///             }
///         }
///         written
///     }
/// }
///
/// let (mut color, mut depth) = ([0_u8; 4], [0.0, 9.0, 0.0, 0.0]);
/// assert_eq!(fill_row(&mut color, &mut depth, (7, 1.0), |x| x != 3), 2);
/// assert_eq!(color, [7, 0, 7, 0]);
/// ```
///
/// A hand-written version for one tier:
///
/// ```
/// #[cfg(target_arch = "x86_64")]
/// mod x86 {
///     use std::arch::x86_64::{_mm_cvtsi128_si32, _mm_loadu_si128, _mm_movemask_epi8};
///
///     /// The length of the ASCII prefix.
///     #[target_feature(enable = "ssse3")]
///     pub fn ascii_prefix(bytes: &[u8]) -> usize {
///         let mut length = 0;
///         for chunk in bytes.as_chunks::<16>().0 {
///             // SAFETY: `chunk` is 16 readable bytes; the load needs no alignment.
///             let mask = _mm_movemask_epi8(unsafe { _mm_loadu_si128(chunk.as_ptr().cast()) });
///             if mask != 0 {
///                 return length + mask.trailing_zeros() as usize;
///             }
///             length += 16;
///         }
///         length + bytes[length..].iter().take_while(|byte| byte.is_ascii()).count()
///     }
/// }
///
/// bmux_cpu_dispatch::dispatch! {
///     tiers: [Ssse3 = x86::ascii_prefix];
///     fn ascii_prefix(bytes: &[u8]) -> usize {
///         bytes.iter().take_while(|byte| byte.is_ascii()).count()
///     }
/// }
///
/// assert_eq!(ascii_prefix("nineteen characters\u{e9}".as_bytes()), 19);
/// ```
///
/// A hand-written version that needs a feature its tier lacks does not compile:
///
#[cfg_attr(target_arch = "x86_64", doc = "```compile_fail,E0133")]
#[cfg_attr(not(target_arch = "x86_64"), doc = "```ignore")]
/// #[target_feature(enable = "avx2")]
/// fn fast(value: &mut u8) {
///     *value += 1;
/// }
///
/// bmux_cpu_dispatch::dispatch! {
///     tiers: [Sse41 = fast];
///     fn add_one(value: &mut u8) {
///         *value += 1;
///     }
/// }
/// ```
#[macro_export]
macro_rules! dispatch {
    (
        tiers: [$($tiers:tt)*];
        $(#[$attr:meta])*
        $vis:vis fn $name:ident < $($rest:tt)*
    ) => {
        $crate::__dispatch! {
            @parameter { [$($tiers)*] [$(#[$attr])*] [$vis] $name } [] [] $($rest)*
        }
    };
    (
        tiers: [$($tiers:tt)*];
        $(#[$attr:meta])*
        $vis:vis fn $name:ident $($rest:tt)*
    ) => {
        $crate::__dispatch! {
            @signature { [$($tiers)*] [$(#[$attr])*] [$vis] $name } [] [] $($rest)*
        }
    };
}

/// [`dispatch!`](crate::dispatch)'s steps.
///
/// The generic parameters are split off first, token by token: `@parameter` at the start of one,
/// `@bounds` within one with its open angle brackets, both carrying the parameters' declaration
/// and the names of the types and constants (what a call names in `::<>`). Then `@signature`
/// takes the arguments and output, `@where` the clause, and `@emit` writes the function.
#[doc(hidden)]
#[macro_export]
macro_rules! __dispatch {
    (@parameter $head:tt $decl:tt $names:tt > $($rest:tt)*) => {
        $crate::__dispatch! { @signature $head $decl $names $($rest)* }
    };
    (@parameter $head:tt [$($decl:tt)*] $names:tt $lifetime:lifetime $($rest:tt)*) => {
        $crate::__dispatch! { @bounds $head [$($decl)* $lifetime] $names [] $($rest)* }
    };
    (@parameter $head:tt [$($decl:tt)*] [$($names:tt)*] const $name:ident $($rest:tt)*) => {
        $crate::__dispatch! {
            @bounds $head [$($decl)* const $name] [$($names)* $name,] [] $($rest)*
        }
    };
    (@parameter $head:tt [$($decl:tt)*] [$($names:tt)*] $name:ident $($rest:tt)*) => {
        $crate::__dispatch! {
            @bounds $head [$($decl)* $name] [$($names)* $name,] [] $($rest)*
        }
    };

    (@bounds $head:tt [$($decl:tt)*] $names:tt [] , $($rest:tt)*) => {
        $crate::__dispatch! { @parameter $head [$($decl)* ,] $names $($rest)* }
    };
    (@bounds $head:tt $decl:tt $names:tt [] > $($rest:tt)*) => {
        $crate::__dispatch! { @signature $head $decl $names $($rest)* }
    };
    // `>>` closing the last bound and the parameters.
    (@bounds $head:tt [$($decl:tt)*] $names:tt [<] >> $($rest:tt)*) => {
        $crate::__dispatch! { @signature $head [$($decl)* >] $names $($rest)* }
    };
    (@bounds $head:tt [$($decl:tt)*] $names:tt [< < $($open:tt)*] >> $($rest:tt)*) => {
        $crate::__dispatch! { @bounds $head [$($decl)* >>] $names [$($open)*] $($rest)* }
    };
    (@bounds $head:tt [$($decl:tt)*] $names:tt [< $($open:tt)*] > $($rest:tt)*) => {
        $crate::__dispatch! { @bounds $head [$($decl)* >] $names [$($open)*] $($rest)* }
    };
    (@bounds $head:tt [$($decl:tt)*] $names:tt [$($open:tt)*] < $($rest:tt)*) => {
        $crate::__dispatch! { @bounds $head [$($decl)* <] $names [< $($open)*] $($rest)* }
    };
    (@bounds $head:tt [$($decl:tt)*] $names:tt [$($open:tt)*] << $($rest:tt)*) => {
        $crate::__dispatch! { @bounds $head [$($decl)* <<] $names [< < $($open)*] $($rest)* }
    };
    (@bounds $head:tt [$($decl:tt)*] $names:tt $open:tt $token:tt $($rest:tt)*) => {
        $crate::__dispatch! { @bounds $head [$($decl)* $token] $names $open $($rest)* }
    };

    (
        @signature $head:tt $decl:tt $names:tt
        ($($arg:ident : $ty:ty),* $(,)?) $(-> $output:ty)? where $($rest:tt)*
    ) => {
        $crate::__dispatch! {
            @where $head $decl $names [$($arg: $ty,)*] [$(-> $output)?] [where] $($rest)*
        }
    };
    (
        @signature $head:tt $decl:tt $names:tt
        ($($arg:ident : $ty:ty),* $(,)?) $(-> $output:ty)? { $($body:tt)* }
    ) => {
        $crate::__dispatch! {
            @emit $head $decl $names [$($arg: $ty,)*] [$(-> $output)?] [] { $($body)* }
        }
    };

    (
        @where $head:tt $decl:tt $names:tt $args:tt $output:tt $clause:tt
        { $($body:tt)* }
    ) => {
        $crate::__dispatch! {
            @emit $head $decl $names $args $output $clause { $($body)* }
        }
    };
    (
        @where $head:tt $decl:tt $names:tt $args:tt $output:tt [$($clause:tt)*]
        $token:tt $($rest:tt)*
    ) => {
        $crate::__dispatch! {
            @where $head $decl $names $args $output [$($clause)* $token] $($rest)*
        }
    };

    (
        @emit
        { [$($tier:ident $(= $path:path)?),* $(,)?] [$($attrs:tt)*] [$vis:vis] $name:ident }
        [$($decl:tt)*] $names:tt [$($arg:ident : $ty:ty,)*] [$($output:tt)*] [$($clause:tt)*]
        $body:tt
    ) => {
        $($attrs)*
        $vis fn $name<$($decl)*>($($arg: $ty),*) $($output)* $($clause)* {
            // Unused where no listed tier is this architecture's.
            #[allow(unused_variables)]
            let active = $crate::active();
            $crate::__dispatch! {
                @tiers active [$($tier $(= $path)?,)*]
                [$($decl)*] $names [$($arg: $ty,)*] [$($output)*] [$($clause)*] $body
            }
            $crate::__dispatch! {
                @run [] [$($decl)*] $names [$($arg: $ty,)*] [$($output)*] [$($clause)*] $body
            }
        }
    };

    (@tiers $active:ident [] $($kernel:tt)*) => {};
    (
        @tiers $active:ident [$tier:ident $(= $path:path)?, $($rest:tt)*] $($kernel:tt)*
    ) => {
        $crate::__tier_features! {
            [$crate::__dispatch!] [@tier] $tier $active [$($path)?] $($kernel)*
        }
        $crate::__dispatch! { @tiers $active [$($rest)*] $($kernel)* }
    };

    // The tier runs the kernel's own body.
    (
        @tier $arch:tt [$($feature:tt)*] $tier:ident $active:ident [] $($kernel:tt)*
    ) => {
        #[cfg(target_arch = $arch)]
        {
            if $active.contains($crate::Tier::$tier) {
                return $crate::__dispatch! {
                    @run [$(#[target_feature(enable = $feature)])*] $($kernel)*
                };
            }
        }
    };
    // The tier runs a hand-written version, called where the tier's features are on: calling it
    // is safe exactly when it needs no others.
    (
        @tier $arch:tt [$($feature:tt)*] $tier:ident $active:ident [$path:path]
        $decl:tt $names:tt [$($arg:ident : $ty:ty,)*] $output:tt $clause:tt $body:tt
    ) => {
        #[cfg(target_arch = $arch)]
        {
            if $active.contains($crate::Tier::$tier) {
                return $crate::__dispatch! {
                    @run [$(#[target_feature(enable = $feature)])*]
                    $decl $names [$($arg: $ty,)*] $output $clause { $path($($arg),*) }
                };
            }
        }
    };

    // Define one version and call it. Its name is visible in the body, so it is an unlikely one.
    (
        @run [] [$($decl:tt)*] [$($names:tt)*]
        [$($arg:ident : $ty:ty,)*] [$($output:tt)*] [$($clause:tt)*] $body:tt
    ) => {{
        fn dispatched_version<$($decl)*>($($arg: $ty),*) $($output)* $($clause)* $body
        dispatched_version::<$($names)*>($($arg),*)
    }};
    (
        @run [$($features:tt)+] [$($decl:tt)*] [$($names:tt)*]
        [$($arg:ident : $ty:ty,)*] [$($output:tt)*] [$($clause:tt)*] $body:tt
    ) => {{
        $($features)+
        fn dispatched_version<$($decl)*>($($arg: $ty),*) $($output)* $($clause)* $body
        // SAFETY: the tier is active, so the CPU has every feature `dispatched_version` is compiled for:
        // detection and `$features` read them from the same table (`__tier_features!`), and an
        // active tier has always been detected (`select`).
        unsafe { dispatched_version::<$($names)*>($($arg),*) }
    }};
}
