//! Responses (Fetch section 2.2.6) and filtered responses.

use switchy_url::Url;

use crate::body::Body;
use crate::error::{NetworkError, NetworkErrorKind};
use crate::headers::{
    HeaderList, is_cors_safelisted_response_header_name, is_forbidden_response_header_name,
};
use crate::mime::MimeType;

/// A response's type.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ResponseType {
    /// A same-origin response (forbidden headers removed).
    Basic,
    /// A CORS response (only safelisted and exposed headers).
    Cors,
    /// An unfiltered response.
    Default,
    /// A network error.
    Error,
    /// An opaque cross-origin `no-cors` response.
    Opaque,
    /// A redirect returned under redirect mode `manual`.
    OpaqueRedirect,
}

impl ResponseType {
    /// The `Response.type` string.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Basic => "basic",
            Self::Cors => "cors",
            Self::Default => "default",
            Self::Error => "error",
            Self::Opaque => "opaque",
            Self::OpaqueRedirect => "opaqueredirect",
        }
    }
}

/// A response's cache state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub enum CacheState {
    /// Not from the cache.
    #[default]
    None,
    /// Served from the cache.
    Local,
    /// Served from the cache after revalidation.
    Validated,
}

/// A response. Filtered responses keep the unfiltered response in `internal`.
#[derive(Debug)]
#[allow(clippy::struct_excessive_bools)]
pub struct Response {
    /// The type.
    pub response_type: ResponseType,
    /// The fetch was aborted.
    pub aborted: bool,
    /// The URL list (empty for opaque responses).
    pub url_list: Vec<Url>,
    /// The status.
    pub status: u16,
    /// The status message.
    pub status_message: Vec<u8>,
    /// The header list.
    pub header_list: HeaderList,
    /// The body.
    pub body: Option<Body>,
    /// The kind of address it came from, if that is known. It is not for responses from the
    /// cache.
    pub address: Option<crate::AddressKind>,
    /// The cache state.
    pub cache_state: CacheState,
    /// Header names exposed by `Access-Control-Expose-Headers`.
    pub cors_exposed_header_names: Vec<String>,
    /// The request had a `Range` header.
    pub range_requested: bool,
    /// The request included credentials.
    pub request_includes_credentials: bool,
    /// Timing information may be exposed.
    pub timing_allow_passed: bool,
    /// The redirect chain crossed origins.
    pub has_cross_origin_redirects: bool,
    /// Why this is a network error.
    pub error: Option<NetworkError>,
    /// The unfiltered response of a filtered response.
    pub internal: Option<Box<Self>>,
}

impl Response {
    /// A `default` response with `status`.
    #[must_use]
    pub const fn new(status: u16) -> Self {
        Self {
            response_type: ResponseType::Default,
            aborted: false,
            url_list: Vec::new(),
            status,
            status_message: Vec::new(),
            header_list: HeaderList::new(),
            body: None,
            address: None,
            cache_state: CacheState::None,
            cors_exposed_header_names: Vec::new(),
            range_requested: false,
            request_includes_credentials: false,
            timing_allow_passed: false,
            has_cross_origin_redirects: false,
            error: None,
            internal: None,
        }
    }

    /// A network error.
    #[must_use]
    pub fn network_error(kind: NetworkErrorKind, message: impl Into<String>) -> Self {
        let mut response = Self::new(0);
        response.response_type = ResponseType::Error;
        response.error = Some(NetworkError::new(kind, message));
        response
    }

    /// From a [`NetworkError`].
    #[must_use]
    pub fn from_error(error: NetworkError) -> Self {
        let mut response = Self::new(0);
        response.response_type = ResponseType::Error;
        response.error = Some(error);
        response
    }

    /// Whether this is a network error.
    #[must_use]
    pub const fn is_network_error(&self) -> bool {
        matches!(self.response_type, ResponseType::Error)
    }

    /// Whether this is a filtered response.
    #[must_use]
    pub const fn is_filtered(&self) -> bool {
        self.internal.is_some()
    }

    /// The internal response (itself when unfiltered).
    #[must_use]
    pub fn internal_response(&self) -> &Self {
        self.internal.as_deref().unwrap_or(self)
    }

    /// The internal response, mutably.
    ///
    /// # Panics
    ///
    /// Never: the internal response is checked first.
    pub fn internal_response_mut(&mut self) -> &mut Self {
        if self.internal.is_some() {
            self.internal.as_deref_mut().expect("checked")
        } else {
            self
        }
    }

    /// The response URL: the last URL in the list.
    #[must_use]
    pub fn url(&self) -> Option<&Url> {
        self.url_list.last()
    }

    /// Whether the status is an ok status (200-299).
    #[must_use]
    pub const fn ok(&self) -> bool {
        self.status >= 200 && self.status <= 299
    }

    /// The MIME type from `Content-Type` ("extract a MIME type").
    #[must_use]
    pub fn mime_type(&self) -> Option<MimeType> {
        self.header_list.extract_mime_type()
    }

    /// Read the whole body (empty when null).
    ///
    /// # Errors
    ///
    /// * The body stream's error.
    pub async fn bytes(&mut self) -> Result<Vec<u8>, NetworkError> {
        match self.body.take() {
            Some(body) => body.read_all(None).await,
            None => Ok(Vec::new()),
        }
    }

    fn filtered(self, response_type: ResponseType) -> Self {
        let mut filtered = Self::new(self.status);
        filtered.response_type = response_type;
        filtered.url_list.clone_from(&self.url_list);
        filtered.status_message.clone_from(&self.status_message);
        filtered.cache_state = self.cache_state;
        filtered
            .cors_exposed_header_names
            .clone_from(&self.cors_exposed_header_names);
        filtered.range_requested = self.range_requested;
        filtered.request_includes_credentials = self.request_includes_credentials;
        filtered.timing_allow_passed = self.timing_allow_passed;
        filtered.has_cross_origin_redirects = self.has_cross_origin_redirects;
        filtered.internal = Some(Box::new(self));
        filtered
    }

    /// A basic filtered response: forbidden response-header names removed. The body
    /// moves to the filtered response.
    #[must_use]
    pub fn into_basic(mut self) -> Self {
        let body = self.body.take();
        let headers: HeaderList = self
            .header_list
            .iter()
            .filter(|(name, _)| !is_forbidden_response_header_name(name))
            .map(|(n, v)| (n.to_string(), v.to_vec()))
            .collect();
        let mut filtered = self.filtered(ResponseType::Basic);
        filtered.header_list = headers;
        filtered.body = body;
        filtered
    }

    /// A CORS filtered response: only CORS-safelisted response headers.
    #[must_use]
    pub fn into_cors(mut self) -> Self {
        let body = self.body.take();
        let exposed = self.cors_exposed_header_names.clone();
        let headers: HeaderList = self
            .header_list
            .iter()
            .filter(|(name, _)| is_cors_safelisted_response_header_name(name, &exposed))
            .map(|(n, v)| (n.to_string(), v.to_vec()))
            .collect();
        let mut filtered = self.filtered(ResponseType::Cors);
        filtered.header_list = headers;
        filtered.body = body;
        filtered
    }

    /// An opaque filtered response: no URL list, status 0, no headers, no body.
    #[must_use]
    pub fn into_opaque(self) -> Self {
        let mut filtered = self.filtered(ResponseType::Opaque);
        filtered.url_list.clear();
        filtered.status = 0;
        filtered.status_message.clear();
        filtered
    }

    /// An opaque-redirect filtered response: status 0, no headers, no body.
    #[must_use]
    pub fn into_opaque_redirect(self) -> Self {
        let mut filtered = self.filtered(ResponseType::OpaqueRedirect);
        filtered.status = 0;
        filtered.status_message.clear();
        filtered
    }

    /// The location URL (Fetch section 2.2.6): `None` when the status is not a redirect
    /// or there is no `Location`; `Some(Err(()))` when it does not parse.
    #[must_use]
    pub fn location_url(&self, request_fragment: Option<&str>) -> Option<Result<Url, ()>> {
        if !is_redirect_status(self.status) {
            return None;
        }
        let values = self.header_list.get_decode_split("location")?;
        if values.len() != 1 {
            return Some(Err(()));
        }
        let base = self.url()?;
        let Ok(mut location) = Url::parse_with_base(&values[0], Some(base)) else {
            return Some(Err(()));
        };
        if location.fragment().is_none()
            && let Some(fragment) = request_fragment
        {
            location.set_hash(fragment);
        }
        Some(Ok(location))
    }
}

/// A redirect status: 301, 302, 303, 307 or 308.
#[must_use]
pub const fn is_redirect_status(status: u16) -> bool {
    matches!(status, 301 | 302 | 303 | 307 | 308)
}

/// A null body status: 101, 103, 204, 205 or 304.
#[must_use]
pub const fn is_null_body_status(status: u16) -> bool {
    matches!(status, 101 | 103 | 204 | 205 | 304)
}
