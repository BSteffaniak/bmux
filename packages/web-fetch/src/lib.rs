//! The WHATWG Fetch Standard for bmux's web engine.
//!
//! Request and response models with the policies fetch applies: CORS ([`cors`]),
//! Content Security Policy ([`csp`]), mixed content, referrer policy, SRI, ORB, cookies
//! and the host's resource policy ([`policy`]), over header and MIME primitives.

#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

pub mod base64;
pub mod body;
pub mod cookies;
pub mod cors;
pub mod csp;
pub mod data_url;
pub mod error;
pub mod headers;
pub mod host;
pub mod mime;
pub mod mixed_content;
pub mod orb;
pub mod policy;
pub mod referrer;
pub mod request;
pub mod response;
pub mod sha512;
pub mod site;
pub mod sri;

pub use body::{Body, BodyStream};
pub use error::{NetworkError, NetworkErrorKind};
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

/// Re-exported so hosts can build URLs without naming `switchy_url` themselves.
pub use switchy_url::{Origin, Url};
