//! The clipboards of simulated machines' desktops, in the place of the native one: each machine
//! has one, which everything that runs there shares, whoever put something on it has ended or not.

use std::collections::BTreeMap;

use switchy_thread::sync::{Mutex, PoisonError};

use crate::ClipboardError;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NativeImage {
    pub(super) width: usize,
    pub(super) height: usize,
    /// Straight (not premultiplied) RGBA pixels, in top-to-bottom row order.
    pub(super) bytes: Vec<u8>,
}

/// What was copied last.
#[derive(Clone)]
enum Copied {
    Text(String),
    Image(NativeImage),
}

#[derive(Default)]
struct Desktop {
    clipboard: Option<Copied>,
    /// The text selected last, which a middle click pastes.
    primary: Option<String>,
}

/// The run's desktops, by machine.
#[derive(Default)]
struct Desktops(Mutex<BTreeMap<String, Desktop>>);

/// Do `work` with the desktop of the machine this runs on.
fn desktop<T>(work: impl FnOnce(&mut Desktop) -> T) -> Result<T, ClipboardError> {
    let machine =
        switchy_network::current_node().ok_or_else(|| ClipboardError::BackendUnavailable {
            os: "no machine".to_owned(),
        })?;
    let desktops = switchy_simulation::state::<Desktops>();
    let mut desktops = desktops.0.lock().unwrap_or_else(PoisonError::into_inner);
    Ok(work(desktops.entry(machine).or_default()))
}

/// The machine this runs on went down, and its desktop with what was copied there.
///
/// # Errors
/// This, as everything here, fails where no machine runs it.
pub fn restart_desktop() -> Result<(), ClipboardError> {
    desktop(|desktop| *desktop = Desktop::default())
}

/// # Errors
/// See [`restart_desktop`].
pub fn copy_text(text: &str) -> Result<(), ClipboardError> {
    desktop(|desktop| desktop.clipboard = Some(Copied::Text(text.to_owned())))
}

/// # Errors
/// See [`restart_desktop`].
pub fn copy_lasting_text(text: &str) -> Result<(), ClipboardError> {
    copy_text(text)
}

/// # Errors
/// See [`restart_desktop`].
pub fn read_text() -> Result<Option<String>, ClipboardError> {
    desktop(|desktop| match &desktop.clipboard {
        Some(Copied::Text(text)) => Some(text.clone()),
        Some(Copied::Image(_)) | None => None,
    })
}

/// # Errors
/// See [`restart_desktop`].
pub fn copy_primary_text(text: &str) -> Result<(), ClipboardError> {
    desktop(|desktop| desktop.primary = Some(text.to_owned()))
}

/// # Errors
/// See [`restart_desktop`].
pub fn read_primary_text() -> Result<Option<String>, ClipboardError> {
    desktop(|desktop| desktop.primary.clone())
}

/// # Errors
/// See [`restart_desktop`].
pub fn copy_image(image: &NativeImage) -> Result<(), ClipboardError> {
    desktop(|desktop| desktop.clipboard = Some(Copied::Image(image.clone())))
}

/// # Errors
/// See [`restart_desktop`].
pub fn read_image() -> Result<Option<NativeImage>, ClipboardError> {
    desktop(|desktop| match &desktop.clipboard {
        Some(Copied::Image(image)) => Some(image.clone()),
        Some(Copied::Text(_)) | None => None,
    })
}

/// The simulated machine this runs on.
#[must_use]
pub fn machine() -> Option<String> {
    switchy_network::current_node()
}

/// Nothing marks what a simulated desktop holds.
///
/// # Errors
/// See [`restart_desktop`].
pub fn holds_secret() -> Result<bool, ClipboardError> {
    desktop(|_| false)
}

/// What is copied stays without a process that owns it.
#[must_use]
pub const fn run_or_register_keeper() -> Option<u8> {
    None
}
