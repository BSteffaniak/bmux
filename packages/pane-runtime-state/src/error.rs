//! `SessionRuntimeError` — shared by session-runtime call-sites.

use bmux_session_models::SessionId;
use switchy_error_derive::Error;
use switchy_uuid::Uuid;

/// Shared error type for session-runtime operations (lookup, write,
/// attach lifecycle). Carried by the plugin's typed service surface.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum SessionRuntimeError {
    /// Session or pane not found in the runtime manager.
    #[error("session runtime not found")]
    NotFound,
    /// Client is not attached to the session.
    #[error("client is not attached to this session")]
    NotAttached,
    /// A response cannot fit within the runtime's encoded payload budget.
    #[error("session runtime response budget exceeded")]
    ResponseBudgetExceeded,
    /// Frozen scrollback of other panes leaves too little room for this pane's.
    #[error("too much scrollback is frozen; leave copy mode in another pane to free some")]
    FrozenScrollbackFull,
    /// The pane's scrollback and images do not fit even with nothing else frozen.
    #[error("this pane's scrollback is too large to freeze")]
    FrozenScrollbackTooLarge,
    /// A pane is taking private input from the clients attached before it.
    #[error(
        "a pane of this session is taking private input; try again when its program is done with it"
    )]
    PrivateInput,
    /// No more clients can be admitted as producers of a pane's input.
    #[error("too many clients or panes take input")]
    InputProducersFull,
    /// The program of the pane that would take the input ended, or never started. The session
    /// and the pane are still there: why it ended is the pane's state reason.
    #[error("the pane's program is not running")]
    PaneExited {
        /// The session that owns the pane, which may not be the one the client attached to.
        session: SessionId,
        /// The pane.
        pane: Uuid,
    },
    /// Pane or session is closed / shutting down.
    #[error("session runtime is closed")]
    Closed,
}
