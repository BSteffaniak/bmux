//! `SessionRuntimeError` — shared by session-runtime call-sites.

use switchy_error_derive::Error;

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
    /// Pane or session is closed / shutting down.
    #[error("session runtime is closed")]
    Closed,
}
