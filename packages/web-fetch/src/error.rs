//! Network errors: why a fetch produced a network error response.

/// The category of a network error.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum NetworkErrorKind {
    /// The resource policy (network access or resource blocking) refused it.
    Policy,
    /// The host is at addresses of this kind only, which is nearer than the request may go. To
    /// scripts this has to look like a host that nobody finds.
    Address(crate::AddressKind),
    /// Content Security Policy blocked it.
    Csp,
    /// Mixed content blocking.
    MixedContent,
    /// A bad port.
    BadPort,
    /// The request mode forbids it (`same-origin`, `no-cors` redirects, local URLs only).
    Mode,
    /// A CORS check or preflight failed.
    Cors,
    /// A redirect was refused (mode `error`, too many, bad location, credentials).
    Redirect,
    /// Subresource integrity did not match.
    Integrity,
    /// Opaque response blocking or `Cross-Origin-Resource-Policy`.
    Orb,
    /// Blocked due to the MIME type or `nosniff`.
    MimeType,
    /// The scheme is not fetchable (or `file:` is disabled).
    Scheme,
    /// A malformed `data:` URL.
    DataUrl,
    /// No such `blob:` URL or a non-`GET` method.
    Blob,
    /// The file could not be read.
    File,
    /// `only-if-cached` with nothing cached.
    Cache,
    /// The transport failed (connect, TLS, protocol, I/O).
    Transport,
    /// A deadline elapsed.
    Timeout,
    /// A resource limit (bytes, concurrency) was exceeded.
    Limit,
    /// The request was malformed (method, headers, body).
    BadRequest,
    /// The fetch was aborted.
    Aborted,
}

/// A network error with a reason (for diagnostics; scripts only see `TypeError`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NetworkError {
    /// The category.
    pub kind: NetworkErrorKind,
    /// A human-readable reason.
    pub message: String,
}

impl NetworkError {
    /// A network error.
    #[must_use]
    pub fn new(kind: NetworkErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
        }
    }
}

impl std::fmt::Display for NetworkError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:?}: {}", self.kind, self.message)
    }
}

impl std::error::Error for NetworkError {}
