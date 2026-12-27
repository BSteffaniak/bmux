//! What the embedder supplies: a clock, `blob:` and `file:` contents, custom schemes and
//! CSP violation reports.

use std::time::SystemTime;

use switchy_url::Url;

use crate::address::AddressRefusal;
use crate::csp::Violation;
use crate::mime::MimeType;
use crate::request::Request;
use crate::response::Response;

/// A `blob:` URL store entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlobEntry {
    /// The blob's bytes.
    pub bytes: Vec<u8>,
    /// The blob's type (may be empty).
    pub content_type: String,
}

/// A file's contents.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileData {
    /// The bytes.
    pub bytes: Vec<u8>,
    /// The type, if the host knows it (otherwise it is sniffed later).
    pub mime_type: Option<MimeType>,
}

/// The embedder's side of fetch. Every method has a default except the clock.
pub trait FetchHost: Send + Sync {
    /// The current time (for cookies, the HTTP cache and the preflight cache). Return
    /// `switchy_time::now()` to follow the simulator.
    fn now(&self) -> SystemTime;

    /// Resolve a `blob:` URL ("blob URL entry").
    fn blob(&self, _url: &Url) -> Option<BlobEntry> {
        None
    }

    /// Read a `file:` URL (only called when the policy allows `file:`).
    ///
    /// # Errors
    ///
    /// * A message when the file cannot be read.
    fn read_file(&self, _url: &Url) -> Result<FileData, String> {
        Err("file: URLs are not supported by this host".to_string())
    }

    /// Answer a request for a scheme fetch does not know (for example a host's
    /// `bmux-page:` asset scheme). `None` makes it a network error.
    fn custom_scheme(&self, _request: &Request) -> Option<Response> {
        None
    }

    /// A CSP violation happened (enforced or report-only).
    fn report_violation(&self, _violation: &Violation) {}

    /// A script asked an address that is nearer than its page's, and was refused.
    fn report_refused_address(&self, _refusal: &AddressRefusal) {}
}

/// A host with a fixed clock and nothing else, for tests and simple embedders.
#[derive(Debug, Clone, Copy)]
pub struct StaticHost {
    /// The time `now` returns.
    pub now: SystemTime,
}

impl Default for StaticHost {
    fn default() -> Self {
        Self {
            now: SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000),
        }
    }
}

impl FetchHost for StaticHost {
    fn now(&self) -> SystemTime {
        self.now
    }
}
