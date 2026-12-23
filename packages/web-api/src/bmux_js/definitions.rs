//! The prelude's definitions as a realm image (track J5, step 3): captured once per process
//! right after a document's definitions stage, then copied into later documents' engines
//! instead of installing the natives and running the definitions again.
//!
//! A capture holds the realm ([`bmux_js::RealmImage`]: its cells, with the prelude's code
//! named by path in its code-cache bytes) and what the native bindings recorded of the
//! definitions ([`BindingsImage`], each kept handle as the value it roots: cell handles name
//! the same cells in every copy). It is keyed by [`ImageKey`]: a document restores it only
//! when its own key is the same. Its natives are bound functions identified by function
//! pointer, reading their document's state from the realm's host data at each call, which
//! the restored document sets ([`super::BmuxJsRuntime`]'s `adopt_definitions`).
//!
//! Capturing is tried on documents on the process's frozen atom base, at most
//! [`MAX_ATTEMPTS`] times: a capture declines while the code-cache bytes a document loaded
//! lack bodies its definitions compiled from source, which a later document's bytes have.
//!
//! `BMUX_JS_DEFINITIONS_IMAGE=0` turns it off (comparisons, the html differential).

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use bmux_js::Value;

use super::ImageKey;
use crate::bindings::BindingsImage;

/// The prelude's definitions as the process keeps them (see the module docs).
pub struct Definitions {
    /// What the realm's definitions depended on.
    pub key: ImageKey,
    /// The realm after the definitions.
    pub realm: Arc<bmux_js::RealmImage>,
    /// What the native bindings recorded of them.
    pub bindings: BindingsImage<Value>,
}

/// The process's definitions (the `Value`s in them are cell handles, which mean the same
/// cells in every copy of the realm).
static DEFINITIONS: Mutex<Option<Arc<Definitions>>> = Mutex::new(None);

/// Captures tried that reached the realm's cells (cheap declines over its state are not
/// counted).
static ATTEMPTS: AtomicUsize = AtomicUsize::new(0);

/// The most captures a process tries.
pub const MAX_ATTEMPTS: usize = 4;

/// Whether realm images of the definitions are on (`BMUX_JS_DEFINITIONS_IMAGE`, read once).
pub fn enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("BMUX_JS_DEFINITIONS_IMAGE").is_none_or(|v| v != "0"))
}

fn store() -> std::sync::MutexGuard<'static, Option<Arc<Definitions>>> {
    DEFINITIONS.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The process's definitions a document under `key` restores, if any.
pub fn for_key(key: &ImageKey) -> Option<Arc<Definitions>> {
    if !enabled() || !key.is_shareable() {
        return None;
    }
    store().as_ref().filter(|d| key.restores(&d.key)).cloned()
}

/// Whether a document under `key` should try to capture its definitions: on, on the frozen
/// base, none kept yet, and tries left.
pub fn wanted(key: &ImageKey) -> bool {
    enabled()
        && key.is_shareable()
        && store().is_none()
        && ATTEMPTS.load(Ordering::Relaxed) < MAX_ATTEMPTS
}

/// Documents set up from the process's definitions (diagnostics).
static RESTORED: AtomicUsize = AtomicUsize::new(0);

/// Counts a document set up from the definitions.
pub fn restored() {
    RESTORED.fetch_add(1, Ordering::Relaxed);
}

/// How many documents of the process were set up from its definitions image, and whether
/// it has one (diagnostics for tests and benchmarks).
#[must_use]
pub fn stats() -> (usize, bool) {
    (RESTORED.load(Ordering::Relaxed), store().is_some())
}

/// Counts a capture that reached the realm's cells.
pub fn attempted() {
    ATTEMPTS.fetch_add(1, Ordering::Relaxed);
}

/// Keeps `definitions` for the process (unless another document's were kept first).
pub fn keep(definitions: Definitions) {
    let mut store = store();
    if store.is_none() {
        *store = Some(Arc::new(definitions));
    }
}
