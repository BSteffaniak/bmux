//! The WHATWG Fetch Standard for bmux's web engine.
//!
//! Primitives: header lists and the `Headers` class ([`headers`]), MIME types and
//! sniffing ([`mime`]), `data:` URLs ([`data_url`]) and Subresource Integrity
//! ([`sri`]).

#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

pub mod base64;
pub mod data_url;
pub mod headers;
pub mod mime;
pub mod sha512;
pub mod sri;

pub use headers::{HeaderList, Headers};
pub use mime::MimeType;
