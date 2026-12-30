//! The WHATWG Fetch Standard for bmux's web engine.
//!
//! * [`Request`] / [`Response`] models with every fetch-relevant field: modes,
//!   credentials, cache and redirect modes, referrer and referrer policy, integrity,
//!   destination, initiator, priority, filtered responses.
//! * The fetch algorithm ([`Fetcher`]): main fetch, scheme fetch (`http(s)`, `data:`,
//!   `blob:`, `about:blank`, `file:` behind a policy flag, custom host schemes),
//!   HTTP fetch, redirects with the spec's checks, the HTTP cache (RFC 9111 via
//!   `switchy_http_cache`) with the fetch cache modes, and cookies via
//!   `switchy_http_cookie` under the credentials modes and `SameSite`.
//! * [`cors`]: the CORS check, preflights and the preflight cache.
//! * [`csp`]: Content Security Policy Level 3 for fetch directives, inline scripts and
//!   styles, `eval`, `base-uri`, `form-action` and `upgrade-insecure-requests`.
//! * [`mixed_content`], [`referrer`], [`sri`], [`orb`].
//! * [`mime`]: MIME type parsing and the MIME Sniffing Standard.
//! * [`policy`]: the host's resource policy (network access from `bmux_html`'s
//!   `NetworkPolicy`, resource blocking, limits, a filter hook).
//!
//! I/O stays behind [`Transport`] (async) or [`BlockingTransport`]; the fetcher reads
//! no clock of its own ([`FetchHost::now`]). [`loopback::LoopbackNetwork`] is an
//! in-process network for tests, [`scripted::ScriptedTransport`] one whose answers come piece by
//! piece when the test says so, and `switchy_transport` (feature `switchy-http`)
//! runs over `switchy_http`'s native client.

#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

pub mod address;
pub mod base64;
pub mod blocking;
pub mod body;
mod cached_body;
pub mod cookies;
pub mod cors;
pub mod csp;
pub mod csp_report;
pub mod data_url;
pub mod error;
pub mod event_stream;
mod fetch;
pub mod headers;
pub mod host;
pub mod limits;
pub mod loopback;
pub mod mime;
pub mod mixed_content;
pub mod orb;
pub mod page;
pub mod policy;
pub mod referrer;
pub mod request;
pub mod response;
pub mod scripted;
pub mod sha512;
pub mod site;
pub mod socket;
pub mod sri;
#[cfg(any(
    feature = "switchy-http",
    feature = "switchy-http-simulator",
    feature = "switchy-http-tokio"
))]
pub mod switchy_socket;
#[cfg(any(
    feature = "switchy-http",
    feature = "switchy-http-simulator",
    feature = "switchy-http-tokio"
))]
pub mod switchy_transport;
pub mod transport;

pub use address::{AddressKind, AddressRefusal, PrivateNetworkRule};
pub use blocking::{BlockingFetcher, block_on};
pub use body::{Body, BodyStream};
pub use cached_body::SharedCache;
pub use error::{NetworkError, NetworkErrorKind};
pub use fetch::{FetchConfig, Fetcher};
pub use headers::{HeaderList, Headers};
pub use host::{BlobEntry, FetchHost, FileData, StaticHost};
pub use mime::MimeType;
pub use policy::{FetchLimits, NetworkAccess, ResourceBlocking, ResourcePolicy};
pub use referrer::ReferrerPolicy;
pub use request::{
    CacheMode, CredentialsMode, Destination, FetchClient, Initiator, Mode, PolicyContainer,
    Priority, RedirectMode, Referrer, Request, RequestOrigin,
};
pub use response::{Response, ResponseType};
pub use socket::{Socket, SocketTransport};
pub use transport::{BlockingTransport, HttpRequest, HttpResponse, StreamingTransport, Transport};

/// Re-exported so hosts can build URLs without naming `switchy_url` themselves.
pub use switchy_url::{Origin, Url};
