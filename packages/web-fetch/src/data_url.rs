//! The `data:` URL processor (Fetch Standard, "data: URLs").

use switchy_url::Url;

use crate::base64::forgiving_decode;
use crate::headers::isomorphic_decode;
use crate::mime::MimeType;

/// A processed `data:` URL.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DataUrl {
    /// The MIME type (defaulting to `text/plain;charset=US-ASCII`).
    pub mime_type: MimeType,
    /// The decoded body.
    pub body: Vec<u8>,
}

const fn is_ascii_whitespace_char(c: char) -> bool {
    matches!(c, '\t' | '\n' | '\x0C' | '\r' | ' ')
}

/// The data: URL processor. `None` is failure.
#[must_use]
pub fn process(url: &Url) -> Option<DataUrl> {
    if url.scheme() != "data" {
        return None;
    }
    let input = url.without_fragment();
    let input = input.strip_prefix("data:")?;
    let (mime, encoded_body) = input.split_once(',')?;
    let mut mime = mime.trim_matches(is_ascii_whitespace_char).to_string();
    let mut body = switchy_url::percent::decode(encoded_body.as_bytes()).into_owned();
    if let Some(stripped) = strip_base64_suffix(&mime) {
        body = forgiving_decode(isomorphic_decode(&body).as_bytes())?;
        mime = stripped;
    }
    if mime.starts_with(';') {
        mime.insert_str(0, "text/plain");
    }
    let mime_type = MimeType::parse(&mime).unwrap_or_else(|| {
        let mut default = MimeType::new("text", "plain");
        default.set_parameter("charset", "US-ASCII");
        default
    });
    Some(DataUrl { mime_type, body })
}

/// When `mime` ends with `;`, spaces, then `base64` (case-insensitively), the type
/// without that suffix.
fn strip_base64_suffix(mime: &str) -> Option<String> {
    let lower = mime.to_ascii_lowercase();
    let rest = lower.strip_suffix("base64")?;
    let rest = rest.trim_end_matches(' ');
    let rest = rest.strip_suffix(';')?;
    Some(mime[..rest.len()].to_string())
}

/// Parse `input` as a URL and process it. `None` is failure.
#[must_use]
pub fn process_str(input: &str) -> Option<DataUrl> {
    process(&Url::parse(input).ok()?)
}

#[cfg(test)]
mod tests {
    use super::process_str;

    #[test]
    fn basics() {
        let d = process_str("data:text/plain;base64,SGk=").unwrap();
        assert_eq!(d.body, b"Hi");
        assert_eq!(d.mime_type.serialize(), "text/plain");
        let d = process_str("data:,a%20b").unwrap();
        assert_eq!(d.body, b"a b");
        assert_eq!(d.mime_type.serialize(), "text/plain;charset=US-ASCII");
        assert!(process_str("data:text/html").is_none());
    }
}
