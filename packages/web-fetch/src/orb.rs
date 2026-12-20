//! Opaque Response Blocking (ORB, the successor of CORB): which opaque `no-cors`
//! responses may reach the page.

use crate::headers::HeaderList;
use crate::mime::{MimeType, determine_nosniff, sniff_audio_video, sniff_image};

/// How many body bytes ORB sniffs.
pub const SNIFF_LEN: usize = 1024;

/// An opaque-safelisted MIME type: JavaScript, `text/css` or `image/svg+xml`.
#[must_use]
pub fn is_opaque_safelisted(mime: &MimeType) -> bool {
    mime.is_javascript() || matches!(mime.essence().as_str(), "text/css" | "image/svg+xml")
}

const NEVER_SNIFFED: &[&str] = &[
    "application/gzip",
    "application/msexcel",
    "application/mspowerpoint",
    "application/msword",
    "application/msword-template",
    "application/pdf",
    "application/vnd.ces-quickpoint",
    "application/vnd.ces-quicksheet",
    "application/vnd.ces-quickword",
    "application/vnd.ms-excel",
    "application/vnd.ms-excel.sheet.macroenabled.12",
    "application/vnd.ms-powerpoint",
    "application/vnd.ms-powerpoint.presentation.macroenabled.12",
    "application/vnd.ms-word",
    "application/vnd.ms-word.document.12",
    "application/vnd.ms-word.document.macroenabled.12",
    "application/vnd.msword",
    "application/vnd.openxmlformats-officedocument.presentationml.presentation",
    "application/vnd.openxmlformats-officedocument.presentationml.template",
    "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
    "application/vnd.openxmlformats-officedocument.spreadsheetml.template",
    "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
    "application/vnd.openxmlformats-officedocument.wordprocessingml.template",
    "application/vnd.presentation-openxml",
    "application/vnd.presentation-openxmlm",
    "application/vnd.spreadsheet-openxml",
    "application/vnd.wordprocessing-openxml",
    "application/x-gzip",
    "application/x-protobuf",
    "application/x-protobuffer",
    "application/zip",
    "audio/mpegurl",
    "multipart/byteranges",
    "multipart/signed",
    "text/event-stream",
    "text/csv",
    "text/vtt",
];

/// An opaque-blocklisted-never-sniffed MIME type.
#[must_use]
pub fn is_never_sniffed(mime: &MimeType) -> bool {
    NEVER_SNIFFED.contains(&mime.essence().as_str())
}

/// ORB's verdict.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OrbDecision {
    /// The response may be used.
    Allow,
    /// The response is blocked (a network error).
    Block(&'static str),
}

/// Decide whether an opaque response may reach the page, from its status, headers
/// and the first bytes of its body.
#[must_use]
pub fn check(status: u16, headers: &HeaderList, body_prefix: &[u8]) -> OrbDecision {
    let mime = headers.extract_mime_type();
    let nosniff = determine_nosniff(headers);
    if let Some(mime) = &mime {
        if is_opaque_safelisted(mime) {
            return OrbDecision::Allow;
        }
        if is_never_sniffed(mime) {
            return OrbDecision::Block("opaque-blocklisted MIME type");
        }
    }
    let prefix = &body_prefix[..body_prefix.len().min(SNIFF_LEN)];
    if sniff_image(prefix).is_some() || sniff_audio_video(prefix).is_some() {
        return OrbDecision::Allow;
    }
    if nosniff {
        return OrbDecision::Block("nosniff response that is not a safelisted type");
    }
    if !(200..=299).contains(&status) {
        return OrbDecision::Block("non-ok status");
    }
    if let Some(mime) = &mime {
        let essence = mime.essence();
        if essence.starts_with("image/")
            || essence.starts_with("audio/")
            || essence.starts_with("video/")
        {
            return OrbDecision::Block("media type that does not sniff as media");
        }
    }
    if has_json_security_prefix(prefix) {
        return OrbDecision::Block("JSON security prefix");
    }
    if mime.as_ref().is_some_and(MimeType::is_html) && looks_like_html(prefix) {
        return OrbDecision::Block("HTML");
    }
    if mime
        .as_ref()
        .is_some_and(|m| m.is_xml() && m.essence() != "image/svg+xml")
        && looks_like_xml(prefix)
    {
        return OrbDecision::Block("XML");
    }
    if is_json(body_prefix) {
        return OrbDecision::Block("JSON");
    }
    OrbDecision::Allow
}

fn skip_ws(bytes: &[u8]) -> &[u8] {
    let start = bytes
        .iter()
        .position(|b| !matches!(b, b'\t' | b'\n' | 0x0C | b'\r' | b' '))
        .unwrap_or(bytes.len());
    &bytes[start..]
}

fn has_json_security_prefix(bytes: &[u8]) -> bool {
    let bytes = skip_ws(bytes);
    bytes.starts_with(b")]}'") || bytes.starts_with(b"{}&&") || bytes.starts_with(b"for(;;);")
}

fn looks_like_html(bytes: &[u8]) -> bool {
    let bytes = skip_ws(bytes);
    let lower: Vec<u8> = bytes.iter().take(16).map(u8::to_ascii_lowercase).collect();
    lower.starts_with(b"<!doctype html")
        || lower.starts_with(b"<html")
        || lower.starts_with(b"<head")
        || lower.starts_with(b"<body")
        || lower.starts_with(b"<script")
        || lower.starts_with(b"<!--")
}

fn looks_like_xml(bytes: &[u8]) -> bool {
    skip_ws(bytes).starts_with(b"<?xml")
}

/// Whether `bytes` is a complete JSON text (RFC 8259 syntax; values only checked).
#[must_use]
pub fn is_json(bytes: &[u8]) -> bool {
    let mut p = Json { bytes, pos: 0 };
    p.ws();
    if !p.value(0) {
        return false;
    }
    p.ws();
    p.pos == bytes.len()
}

struct Json<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl Json<'_> {
    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn ws(&mut self) {
        while matches!(self.peek(), Some(b' ' | b'\t' | b'\n' | b'\r')) {
            self.pos += 1;
        }
    }

    fn literal(&mut self, text: &[u8]) -> bool {
        if self.bytes[self.pos..].starts_with(text) {
            self.pos += text.len();
            true
        } else {
            false
        }
    }

    fn value(&mut self, depth: usize) -> bool {
        if depth > 128 {
            return false;
        }
        match self.peek() {
            Some(b'{') => {
                self.pos += 1;
                self.ws();
                if self.peek() == Some(b'}') {
                    self.pos += 1;
                    return true;
                }
                loop {
                    self.ws();
                    if !self.string() {
                        return false;
                    }
                    self.ws();
                    if self.peek() != Some(b':') {
                        return false;
                    }
                    self.pos += 1;
                    self.ws();
                    if !self.value(depth + 1) {
                        return false;
                    }
                    self.ws();
                    match self.peek() {
                        Some(b',') => self.pos += 1,
                        Some(b'}') => {
                            self.pos += 1;
                            return true;
                        }
                        _ => return false,
                    }
                }
            }
            Some(b'[') => {
                self.pos += 1;
                self.ws();
                if self.peek() == Some(b']') {
                    self.pos += 1;
                    return true;
                }
                loop {
                    self.ws();
                    if !self.value(depth + 1) {
                        return false;
                    }
                    self.ws();
                    match self.peek() {
                        Some(b',') => self.pos += 1,
                        Some(b']') => {
                            self.pos += 1;
                            return true;
                        }
                        _ => return false,
                    }
                }
            }
            Some(b'"') => self.string(),
            Some(b't') => self.literal(b"true"),
            Some(b'f') => self.literal(b"false"),
            Some(b'n') => self.literal(b"null"),
            Some(b'-' | b'0'..=b'9') => self.number(),
            _ => false,
        }
    }

    fn string(&mut self) -> bool {
        if self.peek() != Some(b'"') {
            return false;
        }
        self.pos += 1;
        while let Some(b) = self.peek() {
            self.pos += 1;
            match b {
                b'"' => return true,
                b'\\' => {
                    if self.peek().is_none() {
                        return false;
                    }
                    self.pos += 1;
                }
                0..=0x1F => return false,
                _ => {}
            }
        }
        false
    }

    fn number(&mut self) -> bool {
        let start = self.pos;
        if self.peek() == Some(b'-') {
            self.pos += 1;
        }
        let digits = |p: &mut Self| {
            let s = p.pos;
            while p.peek().is_some_and(|b| b.is_ascii_digit()) {
                p.pos += 1;
            }
            p.pos > s
        };
        if !digits(self) {
            return false;
        }
        if self.peek() == Some(b'.') {
            self.pos += 1;
            if !digits(self) {
                return false;
            }
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            self.pos += 1;
            if matches!(self.peek(), Some(b'+' | b'-')) {
                self.pos += 1;
            }
            if !digits(self) {
                return false;
            }
        }
        self.pos > start
    }
}

#[cfg(test)]
mod tests {
    use super::{OrbDecision, check, is_json};
    use crate::headers::HeaderList;

    fn headers(ct: &str) -> HeaderList {
        std::iter::once(("Content-Type", ct)).collect()
    }

    #[test]
    fn decisions() {
        assert_eq!(
            check(200, &headers("text/javascript"), b"{}"),
            OrbDecision::Allow
        );
        assert!(matches!(
            check(200, &headers("application/pdf"), b"%PDF"),
            OrbDecision::Block(_)
        ));
        assert_eq!(
            check(200, &headers("text/html"), b"GIF89a.."),
            OrbDecision::Allow
        );
        assert!(matches!(
            check(200, &headers("text/html"), b"<html>"),
            OrbDecision::Block(_)
        ));
        assert!(matches!(
            check(200, &headers("application/json"), b"{\"a\":1}"),
            OrbDecision::Block(_)
        ));
        assert_eq!(
            check(200, &headers("text/plain"), b"var x = 1;"),
            OrbDecision::Allow
        );
        assert!(matches!(
            check(200, &headers("image/png"), b"not an image"),
            OrbDecision::Block(_)
        ));
        assert!(is_json(b" [1, 2.5e3, \"x\", {\"a\": null}] "));
        assert!(!is_json(b"alert(1)"));
    }
}
