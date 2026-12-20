//! The encoding sniffing algorithm and the `<meta>` prescan (HTML §13.2.3.2).

use super::{Confidence, Encoding};

/// *BOM sniffing*: the encoding a byte order mark names, and the BOM's length.
#[must_use]
pub const fn sniff_bom(bytes: &[u8]) -> Option<(Encoding, usize)> {
    match bytes {
        [0xEF, 0xBB, 0xBF, ..] => Some((Encoding::Utf8, 3)),
        [0xFE, 0xFF, ..] => Some((Encoding::Utf16be, 2)),
        [0xFF, 0xFE, ..] => Some((Encoding::Utf16le, 2)),
        _ => None,
    }
}

/// The *encoding sniffing algorithm* over the bytes available so far.
///
/// `transport` is the encoding from the transport layer (for example a `Content-Type`
/// charset) and `default` the fallback (windows-1252 for legacy web compatibility, UTF-8 in
/// controlled environments). The prescan looks at no more than `prescan_limit` bytes (the
/// standard suggests 1024).
#[must_use]
pub fn sniff(
    bytes: &[u8],
    transport: Option<Encoding>,
    default: Encoding,
    prescan_limit: usize,
) -> (Encoding, Confidence) {
    if let Some((encoding, _)) = sniff_bom(bytes) {
        return (encoding, Confidence::Certain);
    }
    if let Some(encoding) = transport {
        return (encoding, Confidence::Certain);
    }
    let window = &bytes[..bytes.len().min(prescan_limit)];
    if let Some(encoding) = prescan(window) {
        return (encoding, Confidence::Tentative);
    }
    (default, Confidence::Tentative)
}

const fn is_space(byte: u8) -> bool {
    matches!(byte, 0x09 | 0x0A | 0x0C | 0x0D | 0x20)
}

/// *Prescan a byte stream to determine its encoding*, falling back to *get an XML encoding*
/// when the bytes run out.
#[must_use]
pub fn prescan(bytes: &[u8]) -> Option<Encoding> {
    match bytes {
        [0x3C, 0x00, 0x3F, 0x00, 0x78, 0x00, ..] => return Some(Encoding::Utf16le),
        [0x00, 0x3C, 0x00, 0x3F, 0x00, 0x78, ..] => return Some(Encoding::Utf16be),
        _ => {}
    }
    match prescan_meta(bytes) {
        Prescan::Found(encoding) => Some(encoding),
        Prescan::Exhausted => xml_encoding(bytes),
    }
}

enum Prescan {
    Found(Encoding),
    Exhausted,
}

/// A cursor that reports running out of bytes as `None`.
struct Cursor<'a> {
    bytes: &'a [u8],
    position: usize,
}

impl Cursor<'_> {
    fn byte(&self) -> Option<u8> {
        self.bytes.get(self.position).copied()
    }

    fn starts_with_ci(&self, pattern: &[u8]) -> bool {
        self.bytes
            .get(self.position..self.position + pattern.len())
            .is_some_and(|window| window.eq_ignore_ascii_case(pattern))
    }

    /// Advance to the first `target` byte at or after the current position.
    fn seek(&mut self, target: u8) -> Option<()> {
        let offset = self
            .bytes
            .get(self.position..)?
            .iter()
            .position(|&b| b == target)?;
        self.position += offset;
        Some(())
    }
}

fn prescan_meta(bytes: &[u8]) -> Prescan {
    let mut cursor = Cursor { bytes, position: 0 };
    loop {
        let Some(byte) = cursor.byte() else {
            return Prescan::Exhausted;
        };
        if byte == b'<' {
            if cursor.starts_with_ci(b"<!--") {
                // The first '>' preceded by "--", where the dashes may overlap "<!--".
                let start = cursor.position + 2;
                let mut index = start + 2;
                loop {
                    match bytes.get(index) {
                        None => return Prescan::Exhausted,
                        Some(b'>') if bytes[index - 2..index] == *b"--" => break,
                        Some(_) => index += 1,
                    }
                }
                cursor.position = index;
            } else if cursor.starts_with_ci(b"<meta")
                && cursor
                    .bytes
                    .get(cursor.position + 5)
                    .is_some_and(|&b| is_space(b) || b == b'/')
            {
                cursor.position += 5;
                match meta_attributes(&mut cursor) {
                    None => return Prescan::Exhausted,
                    Some(Some(encoding)) => return Prescan::Found(encoding),
                    Some(None) => {}
                }
            } else if bytes
                .get(cursor.position + 1)
                .is_some_and(u8::is_ascii_alphabetic)
                || (bytes.get(cursor.position + 1) == Some(&b'/')
                    && bytes
                        .get(cursor.position + 2)
                        .is_some_and(u8::is_ascii_alphabetic))
            {
                cursor.position += 1;
                loop {
                    match cursor.byte() {
                        None => return Prescan::Exhausted,
                        Some(b) if is_space(b) || b == b'>' => break,
                        Some(_) => cursor.position += 1,
                    }
                }
                loop {
                    match get_attribute(&mut cursor) {
                        None => return Prescan::Exhausted,
                        Some(Some(_)) => {}
                        Some(None) => break,
                    }
                }
            } else if matches!(bytes.get(cursor.position + 1), Some(b'!' | b'/' | b'?')) {
                cursor.position += 1;
                if cursor.seek(b'>').is_none() {
                    return Prescan::Exhausted;
                }
            }
        }
        cursor.position += 1;
    }
}

/// The attributes of a `<meta>` tag. `None` when the bytes ran out, `Some(None)` when the tag
/// declared no usable encoding.
// `None`: the bytes ran out; `Some(None)`: the tag declared no usable encoding.
#[allow(clippy::option_option)]
fn meta_attributes(cursor: &mut Cursor<'_>) -> Option<Option<Encoding>> {
    let mut seen: Vec<Vec<u8>> = Vec::new();
    let mut got_pragma = false;
    let mut need_pragma: Option<bool> = None;
    let mut charset: Option<Option<Encoding>> = None;
    while let Some((name, value)) = get_attribute(cursor)? {
        if seen.contains(&name) {
            continue;
        }
        match name.as_slice() {
            b"http-equiv" => {
                if value == b"content-type" {
                    got_pragma = true;
                }
            }
            b"content" => {
                if let Some(encoding) = extract_meta_charset(&value)
                    && charset.is_none()
                {
                    charset = Some(Some(encoding));
                    need_pragma = Some(true);
                }
            }
            b"charset" => {
                charset = Some(Encoding::for_label_bytes(&value));
                need_pragma = Some(false);
            }
            _ => {}
        }
        seen.push(name);
    }
    let Some(need_pragma) = need_pragma else {
        return Some(None);
    };
    if need_pragma && !got_pragma {
        return Some(None);
    }
    let Some(Some(encoding)) = charset else {
        return Some(None);
    };
    Some(Some(encoding.for_html_declaration()))
}

/// *Get an attribute*. `None` when the bytes ran out, `Some(None)` when there is no attribute.
// `None`: the bytes ran out (the prescan aborts); `Some(None)`: no attribute.
#[allow(clippy::type_complexity, clippy::option_option)]
fn get_attribute(cursor: &mut Cursor<'_>) -> Option<Option<(Vec<u8>, Vec<u8>)>> {
    loop {
        let byte = cursor.byte()?;
        if is_space(byte) || byte == b'/' {
            cursor.position += 1;
        } else {
            break;
        }
    }
    if cursor.byte()? == b'>' {
        return Some(None);
    }
    let mut name = Vec::new();
    let value = Vec::new();
    loop {
        let byte = cursor.byte()?;
        match byte {
            b'=' if !name.is_empty() => {
                cursor.position += 1;
                return attribute_value(cursor, name, value);
            }
            b if is_space(b) => break,
            b'/' | b'>' => return Some(Some((name, value))),
            b => name.push(b.to_ascii_lowercase()),
        }
        cursor.position += 1;
    }
    // Spaces.
    loop {
        let byte = cursor.byte()?;
        if is_space(byte) {
            cursor.position += 1;
        } else {
            break;
        }
    }
    if cursor.byte()? != b'=' {
        return Some(Some((name, value)));
    }
    cursor.position += 1;
    attribute_value(cursor, name, Vec::new())
}

#[allow(clippy::type_complexity, clippy::option_option)] // See `get_attribute`.
fn attribute_value(
    cursor: &mut Cursor<'_>,
    name: Vec<u8>,
    mut value: Vec<u8>,
) -> Option<Option<(Vec<u8>, Vec<u8>)>> {
    loop {
        let byte = cursor.byte()?;
        if is_space(byte) {
            cursor.position += 1;
        } else {
            break;
        }
    }
    let byte = cursor.byte()?;
    match byte {
        b'"' | b'\'' => {
            let quote = byte;
            loop {
                cursor.position += 1;
                let b = cursor.byte()?;
                if b == quote {
                    cursor.position += 1;
                    return Some(Some((name, value)));
                }
                value.push(b.to_ascii_lowercase());
            }
        }
        b'>' => return Some(Some((name, value))),
        b => {
            value.push(b.to_ascii_lowercase());
            cursor.position += 1;
        }
    }
    loop {
        let byte = cursor.byte()?;
        if is_space(byte) || byte == b'>' {
            return Some(Some((name, value)));
        }
        value.push(byte.to_ascii_lowercase());
        cursor.position += 1;
    }
}

/// *Get an XML encoding*: the encoding named by a leading `<?xml ... encoding="...">`.
fn xml_encoding(bytes: &[u8]) -> Option<Encoding> {
    if !bytes.starts_with(b"<?xml") {
        return None;
    }
    let end = bytes.iter().position(|&b| b == b'>')?;
    let declaration = &bytes[..end];
    let found = declaration.windows(8).position(|w| w == b"encoding")?;
    let mut position = found + 8;
    while bytes.get(position).is_some_and(|&b| b <= 0x20) {
        position += 1;
    }
    if bytes.get(position) != Some(&b'=') {
        return None;
    }
    position += 1;
    while bytes.get(position).is_some_and(|&b| b <= 0x20) {
        position += 1;
    }
    let quote = *bytes.get(position)?;
    if quote != b'"' && quote != b'\'' {
        return None;
    }
    position += 1;
    let length = bytes.get(position..)?.iter().position(|&b| b == quote)?;
    let label = &bytes[position..position + length];
    if label.iter().any(|&b| b <= 0x20) {
        return None;
    }
    Encoding::for_label_bytes(label).map(|encoding| {
        if encoding.is_utf16() {
            Encoding::Utf8
        } else {
            encoding
        }
    })
}

/// The *algorithm for extracting a character encoding from a meta element*, applied to a
/// `content` attribute value.
#[must_use]
pub fn extract_meta_charset(value: &[u8]) -> Option<Encoding> {
    let mut position = 0;
    loop {
        let found = value
            .get(position..)?
            .windows(7)
            .position(|w| w.eq_ignore_ascii_case(b"charset"))?;
        position += found + 7;
        while value.get(position).copied().is_some_and(is_space) {
            position += 1;
        }
        if value.get(position) == Some(&b'=') {
            position += 1;
            break;
        }
    }
    while value.get(position).copied().is_some_and(is_space) {
        position += 1;
    }
    let first = *value.get(position)?;
    if first == b'"' || first == b'\'' {
        let rest = &value[position + 1..];
        let end = rest.iter().position(|&b| b == first)?;
        return Encoding::for_label_bytes(&rest[..end]);
    }
    let rest = &value[position..];
    let end = rest
        .iter()
        .position(|&b| is_space(b) || b == b';')
        .unwrap_or(rest.len());
    Encoding::for_label_bytes(&rest[..end])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bom_wins() {
        assert_eq!(
            sniff(
                b"\xEF\xBB\xBF<meta charset=latin2>",
                None,
                Encoding::Windows1252,
                1024
            ),
            (Encoding::Utf8, Confidence::Certain)
        );
    }

    #[test]
    fn prescan_finds_meta() {
        assert_eq!(prescan(b"<meta charset=\"utf-8\">"), Some(Encoding::Utf8));
        assert_eq!(
            prescan(b"<!-- <meta charset=latin2> --><meta charset=koi8-r>"),
            Some(Encoding::Koi8R)
        );
        assert_eq!(
            prescan(b"<meta http-equiv=Content-Type content='text/html; charset=iso-8859-2'>"),
            Some(Encoding::Iso88592)
        );
        assert_eq!(
            prescan(b"<meta content='text/html; charset=iso-8859-2'>"),
            None
        );
        assert_eq!(prescan(b"<meta charset=utf-16>"), Some(Encoding::Utf8));
        assert_eq!(
            prescan(b"<?xml version='1.0' encoding='koi8-r'?>"),
            Some(Encoding::Koi8R)
        );
    }

    #[test]
    fn extracts_content_charset() {
        assert_eq!(
            extract_meta_charset(b"text/html; charset=utf-8"),
            Some(Encoding::Utf8)
        );
        assert_eq!(
            extract_meta_charset(b"text/html; charset = 'latin2'"),
            Some(Encoding::Iso88592)
        );
        assert_eq!(extract_meta_charset(b"charset"), None);
        assert_eq!(extract_meta_charset(b"text/html; charset=\"utf-8"), None);
    }
}
