//! The native stack left to code that recurses with its input.
//!
//! The parser and the compiler recurse once per level of nesting in the source, and proxies
//! once per proxy in a chain, so a page could overflow the thread's stack, which aborts the
//! process. A host that runs untrusted scripts tells the engine how much stack its thread
//! has ([`set_thread_stack`]); what recurses then checks the stack pointer against it and
//! throws the `RangeError` of a call stack too deep. Without it there is no check.
//!
//! Walks over the syntax tree that cannot fail stop early instead and leave a mark
//! ([`low`]); compiling ends in the same error when one did ([`finish`]).

use std::cell::Cell;

use crate::lexer::SyntaxError;

/// The message of the error a check throws.
pub const TOO_DEEP: &str = "Maximum call stack size exceeded";

thread_local! {
    /// The lowest address checks accept (`0`: no limit).
    static LIMIT: Cell<usize> = const { Cell::new(0) };
    /// [`LIMIT`] as it was before memory ran out ([`exhaust`]), while it is.
    static BEFORE: Cell<Option<usize>> = const { Cell::new(None) };
    /// A walk stopped early since the last [`start`].
    static STOPPED: Cell<bool> = const { Cell::new(false) };
}

/// Tells the engine that scripts may use `bytes` of the current thread's stack below the
/// caller.
///
/// An eighth of it stays in reserve for what runs between two checks. Call it near the start
/// of the thread, before scripts run.
pub fn set_thread_stack(bytes: usize) {
    LIMIT.set(here().saturating_sub(bytes - bytes / 8));
}

/// About where the stack pointer is (stacks grow down on every supported platform).
#[inline(always)]
#[allow(clippy::inline_always)] // The address must be of the caller's frame.
fn here() -> usize {
    let mark = 0_u8;
    std::ptr::from_ref(&mark).addr()
}

/// Ends the parse or compilation under way: its memory is used up
/// ([`Arena::set_budget`](crate::arena::Arena::set_budget)). Every check fails until
/// [`recover`], so what recurses with the source needs no second check.
pub(crate) fn exhaust() {
    if BEFORE.get().is_none() {
        BEFORE.set(Some(LIMIT.replace(usize::MAX)));
    }
}

/// Whether memory ran out ([`exhaust`]).
pub(crate) fn exhausted() -> bool {
    BEFORE.get().is_some()
}

/// Checks the stack alone again, after [`exhaust`].
pub(crate) fn recover() {
    if let Some(limit) = BEFORE.take() {
        LIMIT.set(limit);
    }
}

/// Whether the size of the stack was told ([`set_thread_stack`]).
pub(crate) fn is_known() -> bool {
    LIMIT.get() != 0
}

/// Whether the stack is used up to its reserve.
#[inline]
#[must_use]
pub fn is_low() -> bool {
    here() < LIMIT.get()
}

/// [`is_low`], for a walk that then stops early: [`finish`] reports it.
#[inline]
#[must_use]
pub fn low() -> bool {
    let low = is_low();
    if low {
        STOPPED.set(true);
    }
    low
}

/// Fails when the stack is used up to its reserve.
///
/// # Errors
///
/// * The stack is low.
#[inline]
pub fn check(offset: u32) -> Result<(), SyntaxError> {
    if is_low() {
        return Err(SyntaxError::too_deep(offset));
    }
    Ok(())
}

/// Forgets earlier walks that stopped: a parse starts.
pub fn start() {
    STOPPED.set(false);
}

/// Fails when a walk since [`start`] stopped early, since what was compiled relied on it.
///
/// # Errors
///
/// * A walk stopped early.
pub fn finish() -> Result<(), SyntaxError> {
    if STOPPED.replace(false) {
        return Err(SyntaxError::too_deep(0));
    }
    Ok(())
}
