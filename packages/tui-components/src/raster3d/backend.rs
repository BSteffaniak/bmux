//! Who draws a recorded scene.

use std::fmt;
use std::sync::Arc;

use super::output::{RenderSpec, Rendered};
use super::scene::SceneList;

/// Draws [`SceneList`]s: the CPU ([`CpuBackend`](super::CpuBackend)), a GPU.
///
/// A frame is submitted, then collected, so a backend may finish it while the caller goes on,
/// and a caller may keep frames in flight and show each one later. [`Self::render`] does both
/// for one that wants its frame now. Submit what may be drawn side by side (two views of one
/// frame) before collecting any of it.
///
/// Whatever draws it, a scene means what [`SceneList`] says; [`CpuBackend`](super::CpuBackend)
/// is the reference, whose output is the same bits on every machine. Another backend may differ
/// by rounding, never by leaving something out: it refuses what it cannot do
/// ([`RenderError::Unsupported`]), and the caller asks another.
pub trait RenderBackend: fmt::Debug + Send {
    /// What it is, for logs, listings and settings screens.
    fn info(&self) -> BackendInfo;

    /// Whether it can give what `spec` asks for.
    ///
    /// # Errors
    ///
    /// * [`RenderError::Unsupported`], naming what it cannot do
    fn supports(&self, spec: &RenderSpec) -> Result<(), RenderError>;

    /// Start drawing `scene`. Frames are drawn in the order they are submitted, as far as one
    /// depends on another ([`RenderSpec::stream`]).
    ///
    /// # Errors
    ///
    /// * If the backend cannot draw it. The caller still holds the scene, to draw it elsewhere
    fn submit(&mut self, scene: &Arc<SceneList>, spec: &RenderSpec) -> Result<Ticket, RenderError>;

    /// The frame submitted for `ticket`, once. `None` only when it is not finished and `wait`
    /// is [`Wait::Poll`]: it can be collected later.
    ///
    /// Tickets may be collected in any order, and one may be left: a backend keeps a limited
    /// number of uncollected frames (at least 8) and drops the oldest beyond it.
    ///
    /// # Errors
    ///
    /// * [`RenderError::UnknownTicket`] for a frame collected or dropped before
    /// * If drawing it failed
    fn collect(&mut self, ticket: Ticket, wait: Wait) -> Result<Option<Rendered>, RenderError>;

    /// Draw `scene` and wait for it.
    ///
    /// # Errors
    ///
    /// * As [`Self::submit`] and [`Self::collect`]
    fn render(
        &mut self,
        scene: &Arc<SceneList>,
        spec: &RenderSpec,
    ) -> Result<Rendered, RenderError> {
        let ticket = self.submit(scene, spec)?;
        self.collect(ticket, Wait::Block)?
            .ok_or(RenderError::UnknownTicket)
    }
}

/// A frame submitted to a backend, to collect it by. Only that backend knows it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Ticket(u64);

impl Ticket {
    /// The ticket of a backend's `number`th frame. For backends: a caller gets its tickets from
    /// [`RenderBackend::submit`].
    #[must_use]
    pub const fn new(number: u64) -> Self {
        Self(number)
    }

    /// The number it was made with.
    #[must_use]
    pub const fn number(self) -> u64 {
        self.0
    }
}

/// Whether [`RenderBackend::collect`] waits for an unfinished frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Wait {
    /// Until it is finished.
    Block,
    /// Not at all.
    Poll,
}

/// What a backend is.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct BackendInfo {
    /// What draws: `CPU`, or an adapter's name.
    pub name: String,
    /// How: the instruction tier and the threads, or the driver.
    pub detail: String,
    /// Whether it draws on a GPU.
    pub gpu: bool,
}

impl BackendInfo {
    /// A backend on `name`, using `detail`.
    #[must_use]
    pub fn new(name: impl Into<String>, detail: impl Into<String>, gpu: bool) -> Self {
        Self {
            name: name.into(),
            detail: detail.into(),
            gpu,
        }
    }
}

/// Why a frame was not drawn.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum RenderError {
    /// The backend cannot do this at all.
    Unsupported(String),
    /// No frame waits for this ticket: it was collected or dropped.
    UnknownTicket,
    /// What the backend draws on is gone (a GPU reset, an adapter removed). It draws nothing
    /// any more: use another.
    DeviceLost(String),
    /// Drawing this frame failed; another may work.
    Failed(String),
}

impl fmt::Display for RenderError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unsupported(what) => write!(f, "not supported: {what}"),
            Self::UnknownTicket => f.write_str("no frame waits for this ticket"),
            Self::DeviceLost(why) => write!(f, "the device is lost: {why}"),
            Self::Failed(why) => write!(f, "drawing the frame failed: {why}"),
        }
    }
}

impl std::error::Error for RenderError {}
