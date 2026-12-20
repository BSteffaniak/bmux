//! MIME types and MIME sniffing (WHATWG MIME Sniffing Standard).
//!
//! * [`MimeType`]: parsing and serialization (section 4), groups (section 4.6).
//! * [`sniff`]: the MIME type sniffing algorithm (section 7) with the context-specific
//!   variants for images, audio and video, and fonts (section 8), including the MP4,
//!   `WebM` and MP3 signatures.

use crate::headers::{HeaderList, collect_http_quoted_string, split_header_value};

/// A parsed MIME type record.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct MimeType {
    type_: String,
    subtype: String,
    parameters: Vec<(String, String)>,
}

const fn is_token_char(c: char) -> bool {
    c.is_ascii() && crate::headers::is_token_byte(c as u8)
}

const fn is_quoted_string_token_char(c: char) -> bool {
    matches!(c, '\t' | ' '..='~' | '\u{80}'..='\u{FF}')
}

const fn is_http_whitespace_char(c: char) -> bool {
    matches!(c, '\t' | '\n' | '\r' | ' ')
}

impl MimeType {
    /// A MIME type with no parameters. `type_` and `subtype` are lowercased.
    #[must_use]
    pub fn new(type_: &str, subtype: &str) -> Self {
        Self {
            type_: type_.to_ascii_lowercase(),
            subtype: subtype.to_ascii_lowercase(),
            parameters: Vec::new(),
        }
    }

    /// "Parse a MIME type" from a string. `None` is failure.
    #[must_use]
    pub fn parse(input: &str) -> Option<Self> {
        let trimmed = input.trim_matches(is_http_whitespace_char);
        let chars: Vec<char> = trimmed.chars().collect();
        let mut position = 0;
        let start = position;
        while position < chars.len() && chars[position] != '/' {
            position += 1;
        }
        let type_: String = chars[start..position].iter().collect();
        if type_.is_empty() || !type_.chars().all(is_token_char) || position >= chars.len() {
            return None;
        }
        position += 1;
        let start = position;
        while position < chars.len() && chars[position] != ';' {
            position += 1;
        }
        let subtype: String = chars[start..position].iter().collect();
        let subtype = subtype.trim_end_matches(is_http_whitespace_char);
        if subtype.is_empty() || !subtype.chars().all(is_token_char) {
            return None;
        }
        let mut mime = Self::new(&type_, subtype);
        while position < chars.len() {
            // Skip the `;`.
            position += 1;
            while position < chars.len() && is_http_whitespace_char(chars[position]) {
                position += 1;
            }
            let start = position;
            while position < chars.len() && chars[position] != ';' && chars[position] != '=' {
                position += 1;
            }
            let name: String = chars[start..position]
                .iter()
                .collect::<String>()
                .to_ascii_lowercase();
            if position < chars.len() {
                if chars[position] == ';' {
                    continue;
                }
                position += 1;
            }
            if position >= chars.len() {
                break;
            }
            let value = if chars[position] == '"' {
                let value = collect_http_quoted_string(&chars, &mut position, true);
                while position < chars.len() && chars[position] != ';' {
                    position += 1;
                }
                value
            } else {
                let start = position;
                while position < chars.len() && chars[position] != ';' {
                    position += 1;
                }
                let value: String = chars[start..position].iter().collect();
                let value = value.trim_end_matches(is_http_whitespace_char).to_string();
                if value.is_empty() {
                    continue;
                }
                value
            };
            if !name.is_empty()
                && name.chars().all(is_token_char)
                && value.chars().all(is_quoted_string_token_char)
                && !mime.parameters.iter().any(|(n, _)| *n == name)
            {
                mime.parameters.push((name, value));
            }
        }
        Some(mime)
    }

    /// "Parse a MIME type" from bytes (isomorphic decode first).
    #[must_use]
    pub fn parse_bytes(input: &[u8]) -> Option<Self> {
        Self::parse(&crate::headers::isomorphic_decode(input))
    }

    /// The type (lowercase).
    #[must_use]
    pub fn type_(&self) -> &str {
        &self.type_
    }

    /// The subtype (lowercase).
    #[must_use]
    pub fn subtype(&self) -> &str {
        &self.subtype
    }

    /// The essence: `type/subtype`.
    #[must_use]
    pub fn essence(&self) -> String {
        format!("{}/{}", self.type_, self.subtype)
    }

    /// The parameters in order.
    #[must_use]
    pub fn parameters(&self) -> &[(String, String)] {
        &self.parameters
    }

    /// A parameter's value; `name` is compared lowercase.
    #[must_use]
    pub fn parameter(&self, name: &str) -> Option<&str> {
        self.parameters
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    /// Set (or add) a parameter.
    pub fn set_parameter(&mut self, name: &str, value: &str) {
        let name = name.to_ascii_lowercase();
        if let Some(entry) = self.parameters.iter_mut().find(|(n, _)| *n == name) {
            entry.1 = value.to_string();
        } else {
            self.parameters.push((name, value.to_string()));
        }
    }

    /// "Serialize a MIME type".
    #[must_use]
    pub fn serialize(&self) -> String {
        let mut out = self.essence();
        for (name, value) in &self.parameters {
            out.push(';');
            out.push_str(name);
            out.push('=');
            if value.is_empty() || !value.chars().all(is_token_char) {
                out.push('"');
                for c in value.chars() {
                    if c == '"' || c == '\\' {
                        out.push('\\');
                    }
                    out.push(c);
                }
                out.push('"');
            } else {
                out.push_str(value);
            }
        }
        out
    }

    /// An image MIME type: type `image`.
    #[must_use]
    pub fn is_image(&self) -> bool {
        self.type_ == "image"
    }

    /// An audio or video MIME type: type `audio` or `video`, or `application/ogg`.
    #[must_use]
    pub fn is_audio_or_video(&self) -> bool {
        self.type_ == "audio" || self.type_ == "video" || self.essence() == "application/ogg"
    }

    /// A font MIME type.
    #[must_use]
    pub fn is_font(&self) -> bool {
        self.type_ == "font"
            || matches!(
                self.essence().as_str(),
                "application/font-cff"
                    | "application/font-off"
                    | "application/font-sfnt"
                    | "application/font-ttf"
                    | "application/font-woff"
                    | "application/vnd.ms-fontobject"
                    | "application/vnd.ms-opentype"
            )
    }

    /// A ZIP-based MIME type.
    #[must_use]
    pub fn is_zip_based(&self) -> bool {
        self.subtype.ends_with("+zip") || self.essence() == "application/zip"
    }

    /// An archive MIME type.
    #[must_use]
    pub fn is_archive(&self) -> bool {
        matches!(
            self.essence().as_str(),
            "application/x-rar-compressed" | "application/zip" | "application/x-gzip"
        )
    }

    /// An XML MIME type.
    #[must_use]
    pub fn is_xml(&self) -> bool {
        self.subtype.ends_with("+xml")
            || matches!(self.essence().as_str(), "text/xml" | "application/xml")
    }

    /// An HTML MIME type.
    #[must_use]
    pub fn is_html(&self) -> bool {
        self.essence() == "text/html"
    }

    /// A scriptable MIME type: XML, HTML or PDF.
    #[must_use]
    pub fn is_scriptable(&self) -> bool {
        self.is_xml() || self.is_html() || self.essence() == "application/pdf"
    }

    /// A JavaScript MIME type.
    #[must_use]
    pub fn is_javascript(&self) -> bool {
        is_javascript_essence(&self.essence())
    }

    /// A JSON MIME type.
    #[must_use]
    pub fn is_json(&self) -> bool {
        self.subtype.ends_with("+json")
            || matches!(self.essence().as_str(), "application/json" | "text/json")
    }

    /// "Minimize a supported MIME type" (section 4.7).
    #[must_use]
    pub fn minimize(&self) -> String {
        if self.is_javascript() {
            return "text/javascript".to_string();
        }
        if self.is_json() {
            return "application/json".to_string();
        }
        let essence = self.essence();
        if essence == "image/svg+xml" {
            return essence;
        }
        if self.is_xml() {
            return "application/xml".to_string();
        }
        if supported_image(&essence) || supported_audio_video(&essence) || self.is_html() {
            return essence;
        }
        String::new()
    }
}

impl std::fmt::Display for MimeType {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.serialize())
    }
}

/// Whether `essence` (lowercase) is a JavaScript MIME type essence.
#[must_use]
pub fn is_javascript_essence(essence: &str) -> bool {
    matches!(
        essence.to_ascii_lowercase().as_str(),
        "application/ecmascript"
            | "application/javascript"
            | "application/x-ecmascript"
            | "application/x-javascript"
            | "text/ecmascript"
            | "text/javascript"
            | "text/javascript1.0"
            | "text/javascript1.1"
            | "text/javascript1.2"
            | "text/javascript1.3"
            | "text/javascript1.4"
            | "text/javascript1.5"
            | "text/jscript"
            | "text/livescript"
            | "text/x-ecmascript"
            | "text/x-javascript"
    )
}

/// The image types this sniffer recognizes (and so treats as supported).
fn supported_image(essence: &str) -> bool {
    matches!(
        essence,
        "image/x-icon" | "image/bmp" | "image/gif" | "image/webp" | "image/png" | "image/jpeg"
    )
}

fn supported_audio_video(essence: &str) -> bool {
    matches!(
        essence,
        "audio/aiff"
            | "audio/mpeg"
            | "application/ogg"
            | "audio/midi"
            | "video/avi"
            | "audio/wave"
            | "video/mp4"
            | "video/webm"
    )
}

/// The most bytes of a resource the sniffer reads (the resource header).
pub const RESOURCE_HEADER_LEN: usize = 1445;

struct Pattern {
    bytes: &'static [u8],
    mask: &'static [u8],
    ignore_leading_whitespace: bool,
    tag_terminated: bool,
    mime: &'static str,
}

const fn pat(bytes: &'static [u8], mask: &'static [u8], mime: &'static str) -> Pattern {
    Pattern {
        bytes,
        mask,
        ignore_leading_whitespace: false,
        tag_terminated: false,
        mime,
    }
}

const fn html(bytes: &'static [u8], mask: &'static [u8]) -> Pattern {
    Pattern {
        bytes,
        mask,
        ignore_leading_whitespace: true,
        tag_terminated: true,
        mime: "text/html",
    }
}

const FF4: &[u8] = &[0xFF; 4];

const SCRIPTABLE: &[Pattern] = &[
    html(
        b"<!DOCTYPE HTML",
        &[
            0xFF, 0xFF, 0xDF, 0xDF, 0xDF, 0xDF, 0xDF, 0xDF, 0xDF, 0xFF, 0xDF, 0xDF, 0xDF, 0xDF,
        ],
    ),
    html(b"<HTML", &[0xFF, 0xDF, 0xDF, 0xDF, 0xDF]),
    html(b"<HEAD", &[0xFF, 0xDF, 0xDF, 0xDF, 0xDF]),
    html(b"<SCRIPT", &[0xFF, 0xDF, 0xDF, 0xDF, 0xDF, 0xDF, 0xDF]),
    html(b"<IFRAME", &[0xFF, 0xDF, 0xDF, 0xDF, 0xDF, 0xDF, 0xDF]),
    html(b"<H1", &[0xFF, 0xDF, 0xFF]),
    html(b"<DIV", &[0xFF, 0xDF, 0xDF, 0xDF]),
    html(b"<FONT", &[0xFF, 0xDF, 0xDF, 0xDF, 0xDF]),
    html(b"<TABLE", &[0xFF, 0xDF, 0xDF, 0xDF, 0xDF, 0xDF]),
    html(b"<A", &[0xFF, 0xDF]),
    html(b"<STYLE", &[0xFF, 0xDF, 0xDF, 0xDF, 0xDF, 0xDF]),
    html(b"<TITLE", &[0xFF, 0xDF, 0xDF, 0xDF, 0xDF, 0xDF]),
    html(b"<B", &[0xFF, 0xDF]),
    html(b"<BODY", &[0xFF, 0xDF, 0xDF, 0xDF, 0xDF]),
    html(b"<BR", &[0xFF, 0xDF, 0xDF]),
    html(b"<P", &[0xFF, 0xDF]),
    html(b"<!--", FF4),
    Pattern {
        bytes: b"<?xml",
        mask: &[0xFF; 5],
        ignore_leading_whitespace: true,
        tag_terminated: false,
        mime: "text/xml",
    },
    pat(b"%PDF-", &[0xFF; 5], "application/pdf"),
];

const NON_SCRIPTABLE: &[Pattern] = &[
    pat(b"%!PS-Adobe-", &[0xFF; 11], "application/postscript"),
    pat(
        &[0xFE, 0xFF, 0x00, 0x00],
        &[0xFF, 0xFF, 0x00, 0x00],
        "text/plain",
    ),
    pat(
        &[0xFF, 0xFE, 0x00, 0x00],
        &[0xFF, 0xFF, 0x00, 0x00],
        "text/plain",
    ),
    pat(
        &[0xEF, 0xBB, 0xBF, 0x00],
        &[0xFF, 0xFF, 0xFF, 0x00],
        "text/plain",
    ),
];

const IMAGES: &[Pattern] = &[
    pat(&[0x00, 0x00, 0x01, 0x00], FF4, "image/x-icon"),
    pat(&[0x00, 0x00, 0x02, 0x00], FF4, "image/x-icon"),
    pat(b"BM", &[0xFF, 0xFF], "image/bmp"),
    pat(b"GIF87a", &[0xFF; 6], "image/gif"),
    pat(b"GIF89a", &[0xFF; 6], "image/gif"),
    pat(
        b"RIFF\0\0\0\0WEBPVP",
        &[
            0xFF, 0xFF, 0xFF, 0xFF, 0, 0, 0, 0, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF,
        ],
        "image/webp",
    ),
    pat(
        &[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A],
        &[0xFF; 8],
        "image/png",
    ),
    pat(&[0xFF, 0xD8, 0xFF], &[0xFF; 3], "image/jpeg"),
];

const RIFF_MASK: &[u8] = &[0xFF, 0xFF, 0xFF, 0xFF, 0, 0, 0, 0, 0xFF, 0xFF, 0xFF, 0xFF];

const AUDIO_VIDEO: &[Pattern] = &[
    pat(b"FORM\0\0\0\0AIFF", RIFF_MASK, "audio/aiff"),
    pat(b"ID3", &[0xFF; 3], "audio/mpeg"),
    pat(b"OggS\0", &[0xFF; 5], "application/ogg"),
    pat(b"MThd\0\0\0\x06", &[0xFF; 8], "audio/midi"),
    pat(b"RIFF\0\0\0\0AVI ", RIFF_MASK, "video/avi"),
    pat(b"RIFF\0\0\0\0WAVE", RIFF_MASK, "audio/wave"),
];

const FONTS: &[Pattern] = &[
    pat(
        b"\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0LP",
        &[
            0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
            0, 0, 0, 0, 0, 0xFF, 0xFF,
        ],
        "application/vnd.ms-fontobject",
    ),
    pat(&[0x00, 0x01, 0x00, 0x00], FF4, "font/ttf"),
    pat(b"OTTO", FF4, "font/otf"),
    pat(b"ttcf", FF4, "font/collection"),
    pat(b"wOFF", FF4, "font/woff"),
    pat(b"wOF2", FF4, "font/woff2"),
];

const ARCHIVES: &[Pattern] = &[
    pat(&[0x1F, 0x8B, 0x08], &[0xFF; 3], "application/x-gzip"),
    pat(b"PK\x03\x04", FF4, "application/zip"),
    pat(
        b"Rar \x1A\x07\0",
        &[0xFF; 7],
        "application/x-rar-compressed",
    ),
];

/// The pattern matching algorithm (section 6).
fn pattern_matches(input: &[u8], p: &Pattern) -> bool {
    let mut s = 0;
    if p.ignore_leading_whitespace {
        while s < input.len() && matches!(input[s], 0x09 | 0x0A | 0x0C | 0x0D | 0x20) {
            s += 1;
        }
    }
    if input.len() - s < p.bytes.len() {
        return false;
    }
    for (i, &expected) in p.bytes.iter().enumerate() {
        if input[s + i] & p.mask[i] != expected & p.mask[i] {
            return false;
        }
    }
    if p.tag_terminated {
        return matches!(input.get(s + p.bytes.len()), Some(0x20 | 0x3E));
    }
    true
}

fn match_table(input: &[u8], table: &[Pattern]) -> Option<MimeType> {
    table
        .iter()
        .find(|p| pattern_matches(input, p))
        .and_then(|p| MimeType::parse(p.mime))
}

/// Whether `byte` is a binary data byte.
#[must_use]
pub const fn is_binary_data_byte(byte: u8) -> bool {
    matches!(byte, 0x00..=0x08 | 0x0B | 0x0E..=0x1A | 0x1C..=0x1F)
}

fn header(resource: &[u8]) -> &[u8] {
    &resource[..resource.len().min(RESOURCE_HEADER_LEN)]
}

/// Whether the resource header matches the MP4 signature.
#[must_use]
pub fn matches_mp4(resource: &[u8]) -> bool {
    let seq = header(resource);
    if seq.len() < 12 {
        return false;
    }
    let box_size = u32::from_be_bytes([seq[0], seq[1], seq[2], seq[3]]) as usize;
    if seq.len() < box_size || !box_size.is_multiple_of(4) {
        return false;
    }
    if &seq[4..8] != b"ftyp" {
        return false;
    }
    if &seq[8..11] == b"mp4" {
        return true;
    }
    let mut bytes_read = 16;
    while bytes_read < box_size {
        if seq.get(bytes_read..bytes_read + 3) == Some(b"mp4") {
            return true;
        }
        bytes_read += 4;
    }
    false
}

fn vint_size(seq: &[u8], iter: usize) -> usize {
    let mut mask = 128u8;
    let mut size = 1;
    while size < 8 && size < seq.len() {
        if seq.get(iter).is_some_and(|b| b & mask != 0) {
            break;
        }
        mask >>= 1;
        size += 1;
    }
    size
}

fn matches_padded(seq: &[u8], pattern: &[u8], offset: usize, end: usize) -> bool {
    let mut index = offset;
    while index < end {
        if seq[index] != 0 {
            break;
        }
        index += 1;
    }
    if index > end {
        return false;
    }
    seq.get(index..index + pattern.len()) == Some(pattern)
}

/// Whether the resource header matches the `WebM` signature.
#[must_use]
pub fn matches_webm(resource: &[u8]) -> bool {
    let seq = header(resource);
    let length = seq.len();
    if length < 4 || seq[..4] != [0x1A, 0x45, 0xDF, 0xA3] {
        return false;
    }
    let mut iter = 4;
    while iter < length && iter < 38 {
        if seq.get(iter..iter + 2) == Some(&[0x42, 0x82]) {
            iter += 2;
            if iter >= length {
                break;
            }
            iter += vint_size(seq, iter);
            if iter + 4 > length {
                break;
            }
            if matches_padded(seq, b"webm", iter, length) {
                return true;
            }
        }
        iter += 1;
    }
    false
}

const MP3_RATES: [u32; 15] = [
    0, 32000, 40000, 48000, 56000, 64000, 80000, 96000, 112_000, 128_000, 160_000, 192_000,
    224_000, 256_000, 320_000,
];
const MP25_RATES: [u32; 15] = [
    0, 8000, 16000, 24000, 32000, 40000, 48000, 56000, 64000, 80000, 96000, 112_000, 128_000,
    144_000, 160_000,
];
const SAMPLE_RATES: [u32; 3] = [44100, 48000, 32000];

const fn mp3_header_at(seq: &[u8], s: usize) -> bool {
    if seq.len() < s + 4 {
        return false;
    }
    if seq[s] != 0xFF || seq[s + 1] & 0xE0 != 0xE0 {
        return false;
    }
    let layer = (seq[s + 1] & 0x06) >> 1;
    if layer == 0 {
        return false;
    }
    let bit_rate = (seq[s + 2] & 0xF0) >> 4;
    if bit_rate == 15 {
        return false;
    }
    let sample_rate = (seq[s + 2] & 0x0C) >> 2;
    sample_rate != 3
}

/// Whether the resource header matches an MP3 stream without an ID3 tag.
#[must_use]
pub fn matches_mp3_without_id3(resource: &[u8]) -> bool {
    let seq = header(resource);
    let s = 0;
    if !mp3_header_at(seq, s) {
        return false;
    }
    let version = (seq[s + 1] & 0x18) >> 3;
    let bitrate_index = usize::from((seq[s + 2] & 0xF0) >> 4);
    let bitrate = if version & 0x01 == 0 {
        MP25_RATES[bitrate_index]
    } else {
        MP3_RATES[bitrate_index]
    };
    let freq = SAMPLE_RATES[usize::from((seq[s + 2] & 0x0C) >> 2)];
    let pad = (seq[s + 2] & 0x02) >> 1;
    let scale = if version == 1 { 72 } else { 144 };
    let mut size = (bitrate * scale / freq) as usize;
    if pad != 0 {
        size += 1;
    }
    if size < 4 || size > seq.len() - s {
        return false;
    }
    mp3_header_at(seq, s + size)
}

/// "Rules for identifying an unknown MIME type".
#[must_use]
pub fn identify_unknown(resource: &[u8], sniff_scriptable: bool) -> MimeType {
    let seq = header(resource);
    if sniff_scriptable && let Some(mime) = match_table(seq, SCRIPTABLE) {
        return mime;
    }
    if let Some(mime) = match_table(seq, NON_SCRIPTABLE) {
        return mime;
    }
    if let Some(mime) = sniff_image(seq) {
        return mime;
    }
    if let Some(mime) = sniff_audio_video(seq) {
        return mime;
    }
    if let Some(mime) = match_table(seq, ARCHIVES) {
        return mime;
    }
    if !seq.iter().any(|b| is_binary_data_byte(*b)) {
        return MimeType::new("text", "plain");
    }
    MimeType::new("application", "octet-stream")
}

/// "Rules for distinguishing if a resource is text or binary".
#[must_use]
pub fn text_or_binary(resource: &[u8]) -> MimeType {
    let seq = header(resource);
    if seq.starts_with(&[0xFE, 0xFF])
        || seq.starts_with(&[0xFF, 0xFE])
        || seq.starts_with(&[0xEF, 0xBB, 0xBF])
    {
        return MimeType::new("text", "plain");
    }
    if !seq.iter().any(|b| is_binary_data_byte(*b)) {
        return MimeType::new("text", "plain");
    }
    identify_unknown(seq, false)
}

/// "Rules for sniffing images specifically": `None` is undefined.
#[must_use]
pub fn sniff_image(resource: &[u8]) -> Option<MimeType> {
    match_table(header(resource), IMAGES)
}

/// "Rules for sniffing audio and video specifically": `None` is undefined.
#[must_use]
pub fn sniff_audio_video(resource: &[u8]) -> Option<MimeType> {
    let seq = header(resource);
    if let Some(mime) = match_table(seq, AUDIO_VIDEO) {
        return Some(mime);
    }
    if matches_mp4(seq) {
        return Some(MimeType::new("video", "mp4"));
    }
    if matches_webm(seq) {
        return Some(MimeType::new("video", "webm"));
    }
    if matches_mp3_without_id3(seq) {
        return Some(MimeType::new("audio", "mpeg"));
    }
    None
}

/// "Rules for sniffing fonts specifically": `None` is undefined.
#[must_use]
pub fn sniff_font(resource: &[u8]) -> Option<MimeType> {
    match_table(header(resource), FONTS)
}

/// "Rules for distinguishing if a resource is a feed or HTML".
#[must_use]
pub fn feed_or_html(resource: &[u8], supplied: &MimeType) -> MimeType {
    const RSS: &[u8] = b"http://purl.org/rss/1.0/";
    const RDF: &[u8] = b"http://www.w3.org/1999/02/22-rdf-syntax-ns#";
    let seq = header(resource);
    let at = |s: usize, pattern: &[u8]| seq.get(s..s + pattern.len()) == Some(pattern);
    let mut s = if at(0, &[0xEF, 0xBB, 0xBF]) { 3 } else { 0 };
    loop {
        while s < seq.len() && matches!(seq[s], 0x09 | 0x0A | 0x0D | 0x20) {
            s += 1;
        }
        if s >= seq.len() || seq[s] != b'<' {
            return supplied.clone();
        }
        s += 1;
        if at(s, b"!--") {
            s += 3;
            loop {
                if s >= seq.len() {
                    return supplied.clone();
                }
                if at(s, b"-->") {
                    s += 3;
                    break;
                }
                s += 1;
            }
            continue;
        }
        if at(s, b"!") {
            s += 1;
            loop {
                if s >= seq.len() {
                    return supplied.clone();
                }
                if seq[s] == b'>' {
                    s += 1;
                    break;
                }
                s += 1;
            }
            continue;
        }
        if at(s, b"?") {
            s += 1;
            loop {
                if s >= seq.len() {
                    return supplied.clone();
                }
                if at(s, b"?>") {
                    s += 2;
                    break;
                }
                s += 1;
            }
            continue;
        }
        if at(s, b"rss") {
            return MimeType::new("application", "rss+xml");
        }
        if at(s, b"feed") {
            return MimeType::new("application", "atom+xml");
        }
        if at(s, b"rdf:RDF") {
            s += 7;
            while s < seq.len() {
                if at(s, RSS) {
                    s += RSS.len();
                    while s < seq.len() {
                        if at(s, RDF) {
                            return MimeType::new("application", "rss+xml");
                        }
                        s += 1;
                    }
                    return supplied.clone();
                }
                if at(s, RDF) {
                    s += RDF.len();
                    while s < seq.len() {
                        if at(s, RSS) {
                            return MimeType::new("application", "rss+xml");
                        }
                        s += 1;
                    }
                    return supplied.clone();
                }
                s += 1;
            }
            return supplied.clone();
        }
        return supplied.clone();
    }
}

/// What a resource's HTTP metadata says about its type (section 5.1).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SniffInput {
    /// The supplied MIME type (from `Content-Type`), `None` when undefined.
    pub supplied: Option<MimeType>,
    /// `X-Content-Type-Options: nosniff` was present.
    pub no_sniff: bool,
    /// The `Content-Type` was one of the values old Apache servers sent for everything.
    pub check_for_apache_bug: bool,
}

impl SniffInput {
    /// Read the supplied type and flags from response headers.
    #[must_use]
    pub fn from_headers(headers: &HeaderList) -> Self {
        let raw: Vec<&[u8]> = headers.get_all("content-type").collect();
        let check_for_apache_bug = raw.len() == 1
            && matches!(
                raw[0],
                b"text/plain"
                    | b"text/plain; charset=ISO-8859-1"
                    | b"text/plain; charset=iso-8859-1"
                    | b"text/plain; charset=UTF-8"
            );
        Self {
            supplied: headers.extract_mime_type(),
            no_sniff: determine_nosniff(headers),
            check_for_apache_bug,
        }
    }
}

/// "Determine nosniff" (Fetch section 3.5).
#[must_use]
pub fn determine_nosniff(headers: &HeaderList) -> bool {
    headers
        .get("x-content-type-options")
        .map(|value| split_header_value(&crate::headers::isomorphic_decode(&value)))
        .and_then(|values| values.into_iter().next())
        .is_some_and(|first| first.eq_ignore_ascii_case("nosniff"))
}

/// The MIME type sniffing algorithm (section 7): the computed MIME type of a resource
/// in a browsing context.
#[must_use]
pub fn sniff(input: &SniffInput, resource: &[u8]) -> MimeType {
    let unknown = input.supplied.as_ref().is_none_or(|m| {
        matches!(
            m.essence().as_str(),
            "unknown/unknown" | "application/unknown" | "*/*"
        )
    });
    if unknown {
        return identify_unknown(resource, !input.no_sniff);
    }
    let Some(supplied) = input.supplied.clone() else {
        return identify_unknown(resource, !input.no_sniff);
    };
    if input.no_sniff {
        return supplied;
    }
    if input.check_for_apache_bug {
        return text_or_binary(resource);
    }
    if supplied.is_xml() {
        return supplied;
    }
    if supplied.is_html() {
        return feed_or_html(resource, &supplied);
    }
    if supplied.is_image()
        && supported_image(&supplied.essence())
        && let Some(mime) = sniff_image(resource)
    {
        return mime;
    }
    if supplied.is_audio_or_video()
        && supported_audio_video(&supplied.essence())
        && let Some(mime) = sniff_audio_video(resource)
    {
        return mime;
    }
    supplied
}

/// Where a resource is used, for context-specific sniffing (section 8).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum SniffContext {
    /// A browsing context (a document): the general algorithm.
    Browsing,
    /// An image context (`<img>`, CSS images).
    Image,
    /// An audio or video context.
    AudioVideo,
    /// A font context (`@font-face`).
    Font,
    /// A plugin context: no sniffing.
    Plugin,
    /// A style context: the supplied type.
    Style,
    /// A script context: the supplied type.
    Script,
    /// A text track context: `text/vtt`.
    TextTrack,
}

/// Context-specific sniffing (section 8). `None` is undefined.
#[must_use]
pub fn sniff_in_context(
    context: SniffContext,
    input: &SniffInput,
    resource: &[u8],
) -> Option<MimeType> {
    match context {
        SniffContext::Browsing => Some(sniff(input, resource)),
        SniffContext::Image => {
            if let Some(supplied) = &input.supplied
                && supplied.is_xml()
            {
                return Some(supplied.clone());
            }
            sniff_image(resource).or_else(|| input.supplied.clone())
        }
        SniffContext::AudioVideo => {
            if let Some(supplied) = &input.supplied
                && supplied.is_xml()
            {
                return Some(supplied.clone());
            }
            sniff_audio_video(resource).or_else(|| input.supplied.clone())
        }
        SniffContext::Font => {
            if let Some(supplied) = &input.supplied
                && supplied.is_xml()
            {
                return Some(supplied.clone());
            }
            sniff_font(resource).or_else(|| input.supplied.clone())
        }
        SniffContext::Plugin => Some(
            input
                .supplied
                .clone()
                .unwrap_or_else(|| MimeType::new("application", "octet-stream")),
        ),
        SniffContext::Style | SniffContext::Script => input.supplied.clone(),
        SniffContext::TextTrack => Some(MimeType::new("text", "vtt")),
    }
}

#[cfg(test)]
mod tests {
    use super::{MimeType, SniffInput, identify_unknown, matches_mp4, matches_webm, sniff};

    #[test]
    fn parses_and_serializes() {
        let m = MimeType::parse("Text/HTML; Charset=\"utf-8\"; x=\"a\\\"b\"").unwrap();
        assert_eq!(m.essence(), "text/html");
        assert_eq!(m.parameter("charset"), Some("utf-8"));
        assert_eq!(m.serialize(), "text/html;charset=utf-8;x=\"a\\\"b\"");
        assert!(MimeType::parse("text").is_none());
        assert!(MimeType::parse("/html").is_none());
    }

    #[test]
    fn sniffs_unknown_types() {
        assert_eq!(
            identify_unknown(b"  <html><body>", true).essence(),
            "text/html"
        );
        assert_eq!(identify_unknown(b"<html>", false).essence(), "text/plain");
        assert_eq!(
            identify_unknown(b"\x89PNG\r\n\x1a\n....", true).essence(),
            "image/png"
        );
        assert_eq!(
            identify_unknown(b"%PDF-1.4", true).essence(),
            "application/pdf"
        );
        assert_eq!(
            identify_unknown(b"\x00\x01\x02", true).essence(),
            "application/octet-stream"
        );
        assert_eq!(identify_unknown(b"hello", true).essence(), "text/plain");
        assert_eq!(
            identify_unknown(b"<?xml version", true).essence(),
            "text/xml"
        );
        assert_eq!(identify_unknown(b"<a href", true).essence(), "text/html");
        assert_eq!(identify_unknown(b"<abbr>", true).essence(), "text/plain");
    }

    #[test]
    fn nosniff_and_apache() {
        let input = SniffInput {
            supplied: MimeType::parse("text/plain"),
            no_sniff: false,
            check_for_apache_bug: true,
        };
        assert_eq!(sniff(&input, b"GIF89a\x00\x01").essence(), "image/gif");
        let input = SniffInput {
            supplied: MimeType::parse("image/png"),
            ..SniffInput::default()
        };
        assert_eq!(sniff(&input, b"GIF89a").essence(), "image/gif");
        let feed = SniffInput {
            supplied: MimeType::parse("text/html"),
            ..SniffInput::default()
        };
        assert_eq!(
            sniff(&feed, b"<?xml version='1.0'?>\n<rss version").essence(),
            "application/rss+xml"
        );
        assert_eq!(
            sniff(&feed, b"<!-- x --><feed").essence(),
            "application/atom+xml"
        );
    }

    #[test]
    fn container_signatures() {
        let mut mp4 = vec![0, 0, 0, 0x18];
        mp4.extend_from_slice(b"ftypisom\0\0\0\0isommp42");
        assert!(matches_mp4(&mp4));
        let webm = [
            0x1A, 0x45, 0xDF, 0xA3, 0x42, 0x82, 0x84, b'w', b'e', b'b', b'm', 0, 0,
        ];
        assert!(matches_webm(&webm));
    }
}
