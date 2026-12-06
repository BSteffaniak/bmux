//! Backslash escapes for byte strings written as text, shared by the corpus formats that
//! spell terminal input that way (libvterm's Perl strings, bmux parser traces).

/// Decodes `text`'s backslash escapes into bytes; other characters stand for their UTF-8.
///
/// `\e` (ESC), `\a`, `\b`, `\t`, `\n`, `\r`, `\0`, `\xHH`, `\x{H..}` (at most `0xFF`: byte
/// strings only) and `\` before any other punctuation (itself) are understood. Anything else
/// is an error rather than a guess.
pub fn decode(text: &str) -> Result<Vec<u8>, String> {
    let mut out = Vec::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch != '\\' {
            let mut buf = [0; 4];
            out.extend_from_slice(ch.encode_utf8(&mut buf).as_bytes());
            continue;
        }
        let escape = chars
            .next()
            .ok_or_else(|| format!("{text:?} ends with a lone backslash"))?;
        let byte = match escape {
            'e' => 0x1b,
            'a' => 0x07,
            'b' => 0x08,
            't' => b'\t',
            'n' => b'\n',
            'r' => b'\r',
            '0' => 0,
            'x' => {
                let digits: String = if chars.next_if_eq(&'{').is_some() {
                    chars.by_ref().take_while(|&c| c != '}').collect()
                } else {
                    std::iter::from_fn(|| chars.next_if(char::is_ascii_hexdigit))
                        .take(2)
                        .collect()
                };
                u8::from_str_radix(&digits, 16)
                    .map_err(|_| format!("{text:?}: bad byte escape \\x{digits}"))?
            }
            other if other.is_ascii_punctuation() => {
                u8::try_from(other).map_err(|_| format!("{text:?}: escape \\{other}"))?
            }
            other => return Err(format!("{text:?}: unknown escape \\{other}")),
        };
        out.push(byte);
    }
    Ok(out)
}

/// Encodes `bytes` so [`decode`] gives them back: printable text stays readable, controls and
/// invalid UTF-8 become escapes, and so do spaces at the end (editors strip trailing
/// whitespace).
pub fn encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len());
    for chunk in bytes.utf8_chunks() {
        for ch in chunk.valid().chars() {
            match ch {
                '\x1b' => out.push_str("\\e"),
                '\x07' => out.push_str("\\a"),
                '\x08' => out.push_str("\\b"),
                '\t' => out.push_str("\\t"),
                '\n' => out.push_str("\\n"),
                '\r' => out.push_str("\\r"),
                '\\' => out.push_str("\\\\"),
                ch if ch.is_control() => {
                    let mut buf = [0; 4];
                    for byte in ch.encode_utf8(&mut buf).bytes() {
                        out.push_str(&format!("\\x{byte:02x}"));
                    }
                }
                ch => out.push(ch),
            }
        }
        for byte in chunk.invalid() {
            out.push_str(&format!("\\x{byte:02x}"));
        }
    }
    let trimmed = out.trim_end_matches(' ').len();
    let trailing = out.len() - trimmed;
    out.truncate(trimmed);
    out.push_str(&"\\x20".repeat(trailing));
    out
}

#[test]
fn encode_round_trips_through_decode() {
    let bytes = b"a\x1b[1m\xff\xc3\xa9 \\ \x7f\x00 ";
    assert_eq!(decode(&encode(bytes)).expect("decodes"), bytes);
}
