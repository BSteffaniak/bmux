//! Headers (Fetch Standard section 2.2.2): header lists, validity, the forbidden and
//! safelisted header rules, and the `Headers` class guards.

use std::collections::BTreeSet;

use crate::mime::MimeType;

/// Whether `byte` is HTTP whitespace (TAB, LF, CR or SPACE).
#[must_use]
pub const fn is_http_whitespace(byte: u8) -> bool {
    matches!(byte, b'\t' | b'\n' | b'\r' | b' ')
}

/// Whether `byte` is an HTTP tab or space.
#[must_use]
pub const fn is_http_tab_or_space(byte: u8) -> bool {
    matches!(byte, b'\t' | b' ')
}

/// Whether `byte` is an HTTP token code point (RFC 9110 `tchar`).
#[must_use]
pub const fn is_token_byte(byte: u8) -> bool {
    matches!(byte,
        b'!' | b'#' | b'$' | b'%' | b'&' | b'\'' | b'*' | b'+' | b'-' | b'.' | b'^' | b'_'
        | b'`' | b'|' | b'~' | b'0'..=b'9' | b'A'..=b'Z' | b'a'..=b'z')
}

/// Whether `name` is a header name (a non-empty token).
#[must_use]
pub fn is_header_name(name: &[u8]) -> bool {
    !name.is_empty() && name.iter().all(|byte| is_token_byte(*byte))
}

/// Whether `value` is a header value: no leading or trailing tab or space, and no NUL,
/// CR or LF.
#[must_use]
pub fn is_header_value(value: &[u8]) -> bool {
    if value.first().is_some_and(|b| is_http_tab_or_space(*b))
        || value.last().is_some_and(|b| is_http_tab_or_space(*b))
    {
        return false;
    }
    !value.iter().any(|b| matches!(b, 0 | b'\n' | b'\r'))
}

/// Normalize a potential header value: strip leading and trailing HTTP whitespace.
#[must_use]
pub fn normalize_value(value: &[u8]) -> &[u8] {
    let start = value
        .iter()
        .position(|b| !is_http_whitespace(*b))
        .unwrap_or(value.len());
    let end = value
        .iter()
        .rposition(|b| !is_http_whitespace(*b))
        .map_or(start, |i| i + 1);
    &value[start..end]
}

/// Isomorphic decode: each byte becomes the code point of the same value.
#[must_use]
pub fn isomorphic_decode(bytes: &[u8]) -> String {
    bytes.iter().map(|b| char::from(*b)).collect()
}

/// Isomorphic encode: each code point (which must be at most U+00FF) becomes one byte.
/// `None` when a code point is larger.
#[must_use]
pub fn isomorphic_encode(text: &str) -> Option<Vec<u8>> {
    text.chars()
        .map(|c| u8::try_from(u32::from(c)).ok())
        .collect()
}

/// Collect an HTTP quoted string (Fetch section 2.2.1) from `input` at `*position`, which
/// must be a `"`. With `extract_value`, the unescaped contents; otherwise the raw span.
#[must_use]
pub fn collect_http_quoted_string(
    input: &[char],
    position: &mut usize,
    extract_value: bool,
) -> String {
    let start = *position;
    let mut value = String::new();
    debug_assert_eq!(input.get(*position), Some(&'"'));
    *position += 1;
    loop {
        while let Some(&c) = input.get(*position) {
            if c == '"' || c == '\\' {
                break;
            }
            value.push(c);
            *position += 1;
        }
        let Some(&quote_or_backslash) = input.get(*position) else {
            break;
        };
        *position += 1;
        if quote_or_backslash == '\\' {
            let Some(&escaped) = input.get(*position) else {
                value.push('\\');
                break;
            };
            value.push(escaped);
            *position += 1;
        } else {
            break;
        }
    }
    if extract_value {
        value
    } else {
        input[start..*position].iter().collect()
    }
}

/// Split a decoded header value on commas outside quoted strings, trimming HTTP tabs
/// and spaces ("get, decode, and split" from step 2).
#[must_use]
pub fn split_header_value(input: &str) -> Vec<String> {
    let chars: Vec<char> = input.chars().collect();
    let mut position = 0;
    let mut values = Vec::new();
    let mut temporary = String::new();
    loop {
        while let Some(&c) = chars.get(position) {
            if c == '"' || c == ',' {
                break;
            }
            temporary.push(c);
            position += 1;
        }
        if chars.get(position) == Some(&'"') {
            temporary.push_str(&collect_http_quoted_string(&chars, &mut position, false));
            if position < chars.len() {
                continue;
            }
        }
        values.push(temporary.trim_matches(['\t', ' ']).to_string());
        temporary.clear();
        if position >= chars.len() {
            return values;
        }
        debug_assert_eq!(chars[position], ',');
        position += 1;
    }
}

/// A header value that is malformed for its header's grammar.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InvalidHeaderValue;

impl std::fmt::Display for InvalidHeaderValue {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("invalid header value")
    }
}

impl std::error::Error for InvalidHeaderValue {}

/// A header list: ordered `(name, value)` pairs. Names compare ASCII
/// case-insensitively; the first spelling of a name is kept for later appends.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HeaderList {
    entries: Vec<(String, Vec<u8>)>,
}

impl HeaderList {
    /// An empty list.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            entries: Vec::new(),
        }
    }

    /// The number of entries.
    #[must_use]
    pub const fn len(&self) -> usize {
        self.entries.len()
    }

    /// Whether the list is empty.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Every entry in order.
    pub fn iter(&self) -> impl Iterator<Item = (&str, &[u8])> {
        self.entries.iter().map(|(n, v)| (n.as_str(), v.as_slice()))
    }

    /// Whether the list contains `name`.
    #[must_use]
    pub fn contains(&self, name: &str) -> bool {
        self.entries
            .iter()
            .any(|(n, _)| n.eq_ignore_ascii_case(name))
    }

    /// "Get": the values of `name` joined with `", "`, or `None`.
    #[must_use]
    pub fn get(&self, name: &str) -> Option<Vec<u8>> {
        let mut out: Option<Vec<u8>> = None;
        for (n, v) in &self.entries {
            if n.eq_ignore_ascii_case(name) {
                match &mut out {
                    Some(out) => {
                        out.extend_from_slice(b", ");
                        out.extend_from_slice(v);
                    }
                    None => out = Some(v.clone()),
                }
            }
        }
        out
    }

    /// "Get" decoded as a string (isomorphic decode).
    #[must_use]
    pub fn get_str(&self, name: &str) -> Option<String> {
        self.get(name).map(|v| isomorphic_decode(&v))
    }

    /// Every value of `name`, separately.
    pub fn get_all<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a [u8]> + 'a {
        self.entries
            .iter()
            .filter(move |(n, _)| n.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_slice())
    }

    /// "Get, decode, and split": `None` when `name` is absent.
    #[must_use]
    pub fn get_decode_split(&self, name: &str) -> Option<Vec<String>> {
        self.get(name)
            .map(|value| split_header_value(&isomorphic_decode(&value)))
    }

    /// "Append": add after the others, reusing an existing name's spelling.
    pub fn append(&mut self, name: &str, value: impl Into<Vec<u8>>) {
        let name = self
            .entries
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case(name))
            .map_or_else(|| name.to_string(), |(n, _)| n.clone());
        self.entries.push((name, value.into()));
    }

    /// "Delete": remove every entry named `name`.
    pub fn delete(&mut self, name: &str) {
        self.entries.retain(|(n, _)| !n.eq_ignore_ascii_case(name));
    }

    /// "Set": replace the first entry named `name` and remove the rest, or append.
    pub fn set(&mut self, name: &str, value: impl Into<Vec<u8>>) {
        let value = value.into();
        if let Some(index) = self
            .entries
            .iter()
            .position(|(n, _)| n.eq_ignore_ascii_case(name))
        {
            self.entries[index].1 = value;
            let mut i = index + 1;
            while i < self.entries.len() {
                if self.entries[i].0.eq_ignore_ascii_case(name) {
                    self.entries.remove(i);
                } else {
                    i += 1;
                }
            }
        } else {
            self.entries.push((name.to_string(), value));
        }
    }

    /// "Combine": append `value` to the first entry's value after `", "`, or append.
    pub fn combine(&mut self, name: &str, value: &[u8]) {
        if let Some(entry) = self
            .entries
            .iter_mut()
            .find(|(n, _)| n.eq_ignore_ascii_case(name))
        {
            entry.1.extend_from_slice(b", ");
            entry.1.extend_from_slice(value);
        } else {
            self.entries.push((name.to_string(), value.to_vec()));
        }
    }

    /// "Sort and combine": lowercase names in byte order, values combined except
    /// `Set-Cookie`, which keeps one entry per value.
    #[must_use]
    pub fn sort_and_combine(&self) -> Vec<(String, Vec<u8>)> {
        let names: BTreeSet<String> = self
            .entries
            .iter()
            .map(|(n, _)| n.to_ascii_lowercase())
            .collect();
        let mut out = Vec::new();
        for name in names {
            if name == "set-cookie" {
                for value in self.get_all(&name) {
                    out.push((name.clone(), value.to_vec()));
                }
            } else if let Some(value) = self.get(&name) {
                out.push((name, value));
            }
        }
        out
    }

    /// Converts to `switchy_http_wire` headers, skipping entries it rejects.
    #[must_use]
    pub fn to_wire(&self) -> switchy_http_wire::Headers {
        let mut headers = switchy_http_wire::Headers::new();
        for (name, value) in &self.entries {
            let _ = headers.append(name, value);
        }
        headers
    }

    /// Converts from `switchy_http_wire` headers.
    #[must_use]
    pub fn from_wire(headers: &switchy_http_wire::Headers) -> Self {
        let mut list = Self::new();
        for (name, value) in headers.iter() {
            list.entries.push((name.to_string(), value.to_vec()));
        }
        list
    }

    /// "Extract a length": the `Content-Length` value, `None` if absent, or `Err` if
    /// the values are invalid or differ.
    ///
    /// # Errors
    ///
    /// * [`InvalidHeaderValue`] for a malformed or inconsistent `Content-Length`.
    pub fn extract_length(&self) -> Result<Option<u64>, InvalidHeaderValue> {
        let Some(values) = self.get_decode_split("content-length") else {
            return Ok(None);
        };
        let mut candidate: Option<&str> = None;
        for value in &values {
            match candidate {
                None => candidate = Some(value),
                Some(c) if c != value => return Err(InvalidHeaderValue),
                Some(_) => {}
            }
        }
        let candidate = candidate.unwrap_or("");
        if candidate.is_empty() || !candidate.bytes().all(|b| b.is_ascii_digit()) {
            return Err(InvalidHeaderValue);
        }
        candidate.parse().map(Some).map_err(|_| InvalidHeaderValue)
    }

    /// "Extract a MIME type" (Fetch section 3.1.6). `None` is failure.
    #[must_use]
    pub fn extract_mime_type(&self) -> Option<MimeType> {
        let values = self.get_decode_split("content-type")?;
        let mut charset: Option<String> = None;
        let mut essence: Option<String> = None;
        let mut mime: Option<MimeType> = None;
        for value in values {
            let Some(mut parsed) = MimeType::parse(&value) else {
                continue;
            };
            if parsed.essence() == "*/*" {
                continue;
            }
            let new_essence = parsed.essence();
            let param_charset = parsed.parameter("charset").map(str::to_string);
            if essence.as_deref() == Some(new_essence.as_str()) {
                if param_charset.is_none()
                    && let Some(charset) = &charset
                {
                    parsed.set_parameter("charset", charset);
                }
            } else {
                charset = None;
            }
            if param_charset.is_some() {
                charset = param_charset;
            }
            essence = Some(new_essence);
            mime = Some(parsed);
        }
        mime
    }
}

impl<N: Into<String>, V: Into<Vec<u8>>> FromIterator<(N, V)> for HeaderList {
    fn from_iter<T: IntoIterator<Item = (N, V)>>(iter: T) -> Self {
        let mut list = Self::new();
        for (name, value) in iter {
            let name = name.into();
            list.append(&name, value);
        }
        list
    }
}

/// Whether `method` is `CONNECT`, `TRACE` or `TRACK` (case-insensitively).
#[must_use]
pub fn is_forbidden_method(method: &str) -> bool {
    ["CONNECT", "TRACE", "TRACK"]
        .iter()
        .any(|m| m.eq_ignore_ascii_case(method))
}

/// Whether `method` is `GET`, `HEAD` or `POST` (byte-exact).
#[must_use]
pub fn is_cors_safelisted_method(method: &str) -> bool {
    matches!(method, "GET" | "HEAD" | "POST")
}

/// "Normalize a method": uppercase the six standard methods, leave others as they are.
#[must_use]
pub fn normalize_method(method: &str) -> String {
    for standard in ["DELETE", "GET", "HEAD", "OPTIONS", "POST", "PUT"] {
        if standard.eq_ignore_ascii_case(method) {
            return standard.to_string();
        }
    }
    method.to_string()
}

/// Whether `method` is a method (a token).
#[must_use]
pub fn is_method(method: &str) -> bool {
    is_header_name(method.as_bytes())
}

const FORBIDDEN_REQUEST_HEADER_NAMES: &[&str] = &[
    "accept-charset",
    "accept-encoding",
    "access-control-request-headers",
    "access-control-request-method",
    "connection",
    "content-length",
    "cookie",
    "cookie2",
    "date",
    "dnt",
    "expect",
    "host",
    "keep-alive",
    "origin",
    "referer",
    "set-cookie",
    "te",
    "trailer",
    "transfer-encoding",
    "upgrade",
    "via",
];

/// Whether `(name, value)` is a forbidden request-header.
#[must_use]
pub fn is_forbidden_request_header(name: &str, value: &[u8]) -> bool {
    let lower = name.to_ascii_lowercase();
    if FORBIDDEN_REQUEST_HEADER_NAMES.contains(&lower.as_str())
        || lower.starts_with("proxy-")
        || lower.starts_with("sec-")
    {
        return true;
    }
    if matches!(
        lower.as_str(),
        "x-http-method" | "x-http-method-override" | "x-method-override"
    ) {
        let decoded = isomorphic_decode(value);
        return split_header_value(&decoded)
            .iter()
            .any(|method| is_forbidden_method(method));
    }
    false
}

/// Whether `name` is a forbidden response-header name (`Set-Cookie`, `Set-Cookie2`).
#[must_use]
pub const fn is_forbidden_response_header_name(name: &str) -> bool {
    name.eq_ignore_ascii_case("set-cookie") || name.eq_ignore_ascii_case("set-cookie2")
}

/// Whether `byte` is a CORS-unsafe request-header byte.
#[must_use]
pub const fn is_cors_unsafe_request_header_byte(byte: u8) -> bool {
    (byte < 0x20 && byte != b'\t')
        || matches!(
            byte,
            b'"' | b'('
                | b')'
                | b':'
                | b'<'
                | b'>'
                | b'?'
                | b'@'
                | b'['
                | b'\\'
                | b']'
                | b'{'
                | b'}'
                | 0x7F
        )
}

/// Whether `(name, value)` is a CORS-safelisted request-header.
#[must_use]
pub fn is_cors_safelisted_request_header(name: &str, value: &[u8]) -> bool {
    if value.len() > 128 {
        return false;
    }
    match name.to_ascii_lowercase().as_str() {
        "accept" => !value.iter().any(|b| is_cors_unsafe_request_header_byte(*b)),
        "accept-language" | "content-language" => value.iter().all(|b| {
            b.is_ascii_alphanumeric() || matches!(b, b' ' | b'*' | b',' | b'-' | b'.' | b';' | b'=')
        }),
        "content-type" => {
            if value.iter().any(|b| is_cors_unsafe_request_header_byte(*b)) {
                return false;
            }
            MimeType::parse(&isomorphic_decode(value)).is_some_and(|mime| {
                matches!(
                    mime.essence().as_str(),
                    "application/x-www-form-urlencoded" | "multipart/form-data" | "text/plain"
                )
            })
        }
        "range" => parse_single_range(value, false).is_some_and(|(start, _)| start.is_some()),
        _ => false,
    }
}

/// Parse a single range header value (`bytes=start-end`), `None` on failure. With
/// `allow_whitespace`, HTTP tabs and spaces may appear around the parts.
#[must_use]
pub fn parse_single_range(
    value: &[u8],
    allow_whitespace: bool,
) -> Option<(Option<u64>, Option<u64>)> {
    let data = isomorphic_decode(value);
    let chars: Vec<char> = data.chars().collect();
    let mut position = 0;
    let skip_ws = |position: &mut usize| {
        if allow_whitespace {
            while matches!(chars.get(*position), Some('\t' | ' ')) {
                *position += 1;
            }
        }
    };
    let prefix: String = chars.iter().take(5).collect();
    if !prefix.eq_ignore_ascii_case("bytes") {
        return None;
    }
    position += 5;
    skip_ws(&mut position);
    if chars.get(position) != Some(&'=') {
        return None;
    }
    position += 1;
    skip_ws(&mut position);
    let digits = |position: &mut usize| -> Option<Option<u64>> {
        let start = *position;
        while chars.get(*position).is_some_and(char::is_ascii_digit) {
            *position += 1;
        }
        if start == *position {
            return Some(None);
        }
        chars[start..*position]
            .iter()
            .collect::<String>()
            .parse()
            .ok()
            .map(Some)
    };
    let start = digits(&mut position)?;
    skip_ws(&mut position);
    if chars.get(position) != Some(&'-') {
        return None;
    }
    position += 1;
    skip_ws(&mut position);
    let end = digits(&mut position)?;
    if position < chars.len() {
        return None;
    }
    match (start, end) {
        (None, None) => None,
        (Some(s), Some(e)) if s > e => None,
        _ => Some((start, end)),
    }
}

/// "CORS-unsafe request-header names": the sorted, lowercase names a preflight must
/// announce in `Access-Control-Request-Headers`.
#[must_use]
pub fn cors_unsafe_request_header_names(headers: &HeaderList) -> Vec<String> {
    let mut unsafe_names = Vec::new();
    let mut potentially_unsafe = Vec::new();
    let mut safelisted_value_size = 0usize;
    for (name, value) in headers.iter() {
        if is_cors_safelisted_request_header(name, value) {
            safelisted_value_size += value.len();
            potentially_unsafe.push(name.to_string());
        } else {
            unsafe_names.push(name.to_string());
        }
    }
    if safelisted_value_size > 1024 {
        unsafe_names.extend(potentially_unsafe);
    }
    let set: BTreeSet<String> = unsafe_names
        .iter()
        .map(|n| n.to_ascii_lowercase())
        .collect();
    set.into_iter().collect()
}

/// Whether `name` is a no-CORS-safelisted request-header name.
#[must_use]
pub fn is_no_cors_safelisted_request_header_name(name: &str) -> bool {
    [
        "accept",
        "accept-language",
        "content-language",
        "content-type",
    ]
    .iter()
    .any(|n| n.eq_ignore_ascii_case(name))
}

/// Whether `(name, value)` is a no-CORS-safelisted request-header.
#[must_use]
pub fn is_no_cors_safelisted_request_header(name: &str, value: &[u8]) -> bool {
    is_no_cors_safelisted_request_header_name(name)
        && is_cors_safelisted_request_header(name, value)
}

/// Whether `name` is a privileged no-CORS request-header name (`Range`).
#[must_use]
pub const fn is_privileged_no_cors_request_header_name(name: &str) -> bool {
    name.eq_ignore_ascii_case("range")
}

/// Whether `name` is a CORS-safelisted response-header name given the exposed names
/// (`Access-Control-Expose-Headers`).
#[must_use]
pub fn is_cors_safelisted_response_header_name(name: &str, exposed: &[String]) -> bool {
    [
        "cache-control",
        "content-language",
        "content-length",
        "content-type",
        "expires",
        "last-modified",
        "pragma",
    ]
    .iter()
    .any(|n| n.eq_ignore_ascii_case(name))
        || (exposed.iter().any(|e| e.eq_ignore_ascii_case(name))
            && !is_forbidden_response_header_name(name))
}

/// A `Headers` object's guard.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub enum Guard {
    /// No restrictions.
    #[default]
    None,
    /// A request's headers: forbidden request-headers are ignored.
    Request,
    /// A `no-cors` request's headers: only no-CORS-safelisted headers.
    RequestNoCors,
    /// A response's headers: forbidden response-header names are ignored.
    Response,
    /// Read-only.
    Immutable,
}

/// Why a `Headers` operation threw (`TypeError` in JavaScript).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HeadersError {
    /// The name is not a header name.
    InvalidName,
    /// The value is not a header value.
    InvalidValue,
    /// The guard is `immutable`.
    Immutable,
}

/// The Fetch `Headers` class: a header list under a guard.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Headers {
    list: HeaderList,
    guard: Guard,
}

impl Headers {
    /// Empty headers with `guard`.
    #[must_use]
    pub const fn new(guard: Guard) -> Self {
        Self {
            list: HeaderList::new(),
            guard,
        }
    }

    /// The header list.
    #[must_use]
    pub const fn list(&self) -> &HeaderList {
        &self.list
    }

    /// Takes the header list.
    #[must_use]
    pub fn into_list(self) -> HeaderList {
        self.list
    }

    /// The guard.
    #[must_use]
    pub const fn guard(&self) -> Guard {
        self.guard
    }

    /// Change the guard (as `Request` / `Response` construction does).
    pub const fn set_guard(&mut self, guard: Guard) {
        self.guard = guard;
    }

    /// "Validate": `Ok(false)` means the header is silently ignored.
    fn validate(&self, name: &str, value: &[u8]) -> Result<bool, HeadersError> {
        if !is_header_name(name.as_bytes()) {
            return Err(HeadersError::InvalidName);
        }
        if !is_header_value(value) {
            return Err(HeadersError::InvalidValue);
        }
        match self.guard {
            Guard::Immutable => Err(HeadersError::Immutable),
            Guard::Request if is_forbidden_request_header(name, value) => Ok(false),
            Guard::Response if is_forbidden_response_header_name(name) => Ok(false),
            _ => Ok(true),
        }
    }

    /// `append(name, value)`.
    ///
    /// # Errors
    ///
    /// * [`HeadersError`] when the name or value is invalid or the guard is immutable.
    pub fn append(&mut self, name: &str, value: &[u8]) -> Result<(), HeadersError> {
        let value = normalize_value(value);
        if !self.validate(name, value)? {
            return Ok(());
        }
        if self.guard == Guard::RequestNoCors {
            let temporary = self.list.get(name).map_or_else(
                || value.to_vec(),
                |mut existing| {
                    existing.extend_from_slice(b", ");
                    existing.extend_from_slice(value);
                    existing
                },
            );
            if !is_no_cors_safelisted_request_header(name, &temporary) {
                return Ok(());
            }
        }
        self.list.append(name, value.to_vec());
        if self.guard == Guard::RequestNoCors {
            self.remove_privileged_no_cors();
        }
        Ok(())
    }

    /// `delete(name)`.
    ///
    /// # Errors
    ///
    /// * [`HeadersError`] when the name is invalid or the guard is immutable.
    pub fn delete(&mut self, name: &str) -> Result<(), HeadersError> {
        if !self.validate(name, b"")? {
            return Ok(());
        }
        if self.guard == Guard::RequestNoCors
            && !is_no_cors_safelisted_request_header_name(name)
            && !is_privileged_no_cors_request_header_name(name)
        {
            return Ok(());
        }
        if !self.list.contains(name) {
            return Ok(());
        }
        self.list.delete(name);
        if self.guard == Guard::RequestNoCors {
            self.remove_privileged_no_cors();
        }
        Ok(())
    }

    /// `get(name)`.
    ///
    /// # Errors
    ///
    /// * [`HeadersError::InvalidName`].
    pub fn get(&self, name: &str) -> Result<Option<Vec<u8>>, HeadersError> {
        if !is_header_name(name.as_bytes()) {
            return Err(HeadersError::InvalidName);
        }
        Ok(self.list.get(name))
    }

    /// `getSetCookie()`.
    #[must_use]
    pub fn get_set_cookie(&self) -> Vec<Vec<u8>> {
        self.list
            .get_all("set-cookie")
            .map(<[u8]>::to_vec)
            .collect()
    }

    /// `has(name)`.
    ///
    /// # Errors
    ///
    /// * [`HeadersError::InvalidName`].
    pub fn has(&self, name: &str) -> Result<bool, HeadersError> {
        if !is_header_name(name.as_bytes()) {
            return Err(HeadersError::InvalidName);
        }
        Ok(self.list.contains(name))
    }

    /// `set(name, value)`.
    ///
    /// # Errors
    ///
    /// * [`HeadersError`] when the name or value is invalid or the guard is immutable.
    pub fn set(&mut self, name: &str, value: &[u8]) -> Result<(), HeadersError> {
        let value = normalize_value(value);
        if !self.validate(name, value)? {
            return Ok(());
        }
        if self.guard == Guard::RequestNoCors && !is_no_cors_safelisted_request_header(name, value)
        {
            return Ok(());
        }
        self.list.set(name, value.to_vec());
        if self.guard == Guard::RequestNoCors {
            self.remove_privileged_no_cors();
        }
        Ok(())
    }

    /// The iteration order: sort and combine.
    #[must_use]
    pub fn entries(&self) -> Vec<(String, Vec<u8>)> {
        self.list.sort_and_combine()
    }

    fn remove_privileged_no_cors(&mut self) {
        self.list.delete("range");
    }
}

#[cfg(test)]
mod tests {
    use super::{HeaderList, split_header_value};

    #[test]
    fn get_decode_split_examples() {
        assert_eq!(split_header_value("nosniff,"), vec!["nosniff", ""]);
        assert_eq!(split_header_value(""), vec![""]);
        assert_eq!(
            split_header_value("text/html;\", x/x"),
            vec!["text/html;\", x/x"]
        );
        assert_eq!(
            split_header_value("x/x;test=\"hi\",y/y"),
            vec!["x/x;test=\"hi\"", "y/y"]
        );
        assert_eq!(split_header_value("x / x,,,1"), vec!["x / x", "", "", "1"]);
        assert_eq!(split_header_value("\"1,2\", 3"), vec!["\"1,2\"", "3"]);
    }

    #[test]
    fn list_operations() {
        let mut list = HeaderList::new();
        list.append("Accept", b"a".to_vec());
        list.append("accept", b"b".to_vec());
        assert_eq!(list.get("ACCEPT").as_deref(), Some(&b"a, b"[..]));
        list.set("accept", b"c".to_vec());
        assert_eq!(list.len(), 1);
        assert_eq!(list.iter().next().unwrap().0, "Accept");
    }
}
