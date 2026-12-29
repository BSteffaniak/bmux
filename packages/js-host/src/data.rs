//! The natives under the prelude's `URL`, `URLSearchParams`, `TextEncoder`, `TextDecoder` and
//! `structuredClone`.

use bmux_js::inspect::ObjectView;
use bmux_js::{Gc, JsResult, Runtime, Value};
use switchy_url::Url;

/// The text of argument `i` (`String(value)`, lone surrogates as U+FFFD).
fn text(rt: &mut Runtime, args: &[Value], i: usize) -> JsResult<String> {
    let value = args.get(i).cloned().unwrap_or_default();
    let string = rt.to_string(&value)?;
    Ok(rt.string_text(string))
}

fn strings<'a>(rt: &mut Runtime, parts: impl IntoIterator<Item = &'a str>) -> Value {
    let values = parts.into_iter().map(|p| rt.string_value(p)).collect();
    Value::Object(rt.new_array(values))
}

/// The parts of a URL in the order the prelude's `URL` reads them, or `null`.
fn url_parts(rt: &mut Runtime, url: Option<Url>) -> Value {
    let Some(url) = url else {
        return Value::Null;
    };
    let origin = url.origin().ascii_serialization();
    strings(
        rt,
        [
            url.href(),
            url.protocol(),
            url.username(),
            url.password(),
            url.host_str(),
            url.hostname(),
            url.port_str(),
            url.pathname(),
            url.search(),
            url.hash(),
            &origin,
        ],
    )
}

fn parse_url(href: &str, base: Option<&str>) -> Option<Url> {
    let base = match base {
        Some(base) => Some(Url::parse(base).ok()?),
        None => None,
    };
    Url::parse_with_base(href, base.as_ref()).ok()
}

fn set_url(href: &str, part: &str, value: &str) -> Option<Url> {
    let mut url = Url::parse(href).ok()?;
    match part {
        "href" => url.set_href(value).ok()?,
        "protocol" => url.set_protocol(value),
        "username" => url.set_username(value),
        "password" => url.set_password(value),
        "host" => url.set_host(value),
        "hostname" => url.set_hostname(value),
        "port" => url.set_port(value),
        "pathname" => url.set_pathname(value),
        "search" => url.set_search(value),
        "hash" => url.set_hash(value),
        _ => return None,
    }
    Some(url)
}

/// The windows-1252 characters of 0x80 to 0x9f (the Encoding Standard's index).
const WINDOWS_1252: [u16; 32] = [
    0x20ac, 0x81, 0x201a, 0x192, 0x201e, 0x2026, 0x2020, 0x2021, 0x2c6, 0x2030, 0x160, 0x2039,
    0x152, 0x8d, 0x17d, 0x8f, 0x90, 0x2018, 0x2019, 0x201c, 0x201d, 0x2022, 0x2013, 0x2014, 0x2dc,
    0x2122, 0x161, 0x203a, 0x153, 0x9d, 0x17e, 0x178,
];

/// The encoding a label names (the Encoding Standard's labels of those supported).
fn encoding_for(label: &str) -> Option<&'static str> {
    let label = label
        .trim_matches(['\t', '\n', '\x0c', '\r', ' '])
        .to_ascii_lowercase();
    Some(match label.as_str() {
        "unicode-1-1-utf-8" | "unicode11utf8" | "unicode20utf8" | "utf-8" | "utf8"
        | "x-unicode20utf8" => "utf-8",
        "csunicode" | "iso-10646-ucs-2" | "ucs-2" | "unicode" | "unicodefeff" | "utf-16"
        | "utf-16le" => "utf-16le",
        "unicodefffe" | "utf-16be" => "utf-16be",
        "ansi_x3.4-1968" | "ascii" | "cp1252" | "cp819" | "csisolatin1" | "ibm819"
        | "iso-8859-1" | "iso-ir-100" | "iso8859-1" | "iso88591" | "iso_8859-1"
        | "iso_8859-1:1987" | "l1" | "latin1" | "us-ascii" | "windows-1252" | "x-cp1252" => {
            "windows-1252"
        }
        _ => return None,
    })
}

/// Decoded text and how many bytes at the end are the start of a character still to come.
struct Decoded {
    units: Vec<u16>,
    pending: usize,
}

/// Decodes `bytes`; `None` when they are invalid and `fatal`. With `last`, an unfinished
/// character at the end is invalid instead of pending.
fn decode(bytes: &[u8], encoding: &str, fatal: bool, last: bool) -> Option<Decoded> {
    let mut units = Vec::with_capacity(bytes.len());
    let mut pending = 0;
    match encoding {
        "utf-8" => {
            let mut rest = bytes;
            loop {
                let error = match std::str::from_utf8(rest) {
                    Ok(text) => {
                        units.extend(text.encode_utf16());
                        break;
                    }
                    Err(error) => error,
                };
                let (valid, after) = rest.split_at(error.valid_up_to());
                units.extend(String::from_utf8_lossy(valid).encode_utf16());
                match error.error_len() {
                    None if !last => {
                        pending = after.len();
                        break;
                    }
                    _ if fatal => return None,
                    None => {
                        units.push(0xfffd);
                        break;
                    }
                    Some(len) => {
                        units.push(0xfffd);
                        rest = &after[len..];
                    }
                }
            }
        }
        "windows-1252" => units.extend(bytes.iter().map(|&b| match b {
            0x80..=0x9f => WINDOWS_1252[usize::from(b - 0x80)],
            _ => u16::from(b),
        })),
        _ => {
            let (pairs, odd) = bytes.as_chunks::<2>();
            let mut raw: Vec<u16> = pairs
                .iter()
                .map(|&pair| {
                    if encoding == "utf-16le" {
                        u16::from_le_bytes(pair)
                    } else {
                        u16::from_be_bytes(pair)
                    }
                })
                .collect();
            pending = odd.len();
            if raw.last().is_some_and(|u| (0xd800..0xdc00).contains(u)) {
                raw.pop();
                pending += 2;
            }
            for unit in char::decode_utf16(raw) {
                match unit {
                    Ok(c) => units.extend(c.encode_utf16(&mut [0; 2]).iter()),
                    Err(_) if fatal => return None,
                    Err(_) => units.push(0xfffd),
                }
            }
            if last && pending > 0 {
                if fatal {
                    return None;
                }
                units.push(0xfffd);
                pending = 0;
            }
        }
    }
    Some(Decoded { units, pending })
}

/// What `structuredClone` does with an object, by name.
const fn clone_kind(view: &ObjectView) -> &'static str {
    match view {
        ObjectView::Ordinary | ObjectView::Arguments => "object",
        ObjectView::Array { .. } => "array",
        ObjectView::Error => "error",
        ObjectView::Boxed(Value::Symbol(_)) => "",
        ObjectView::Boxed(_) => "boxed",
        ObjectView::Date(_) => "date",
        ObjectView::RegExp { .. } => "regexp",
        ObjectView::Map(_) => "map",
        ObjectView::Set(_) => "set",
        ObjectView::ArrayBuffer { shared: false, .. } => "buffer",
        ObjectView::ArrayBuffer { shared: true, .. } => "shared",
        ObjectView::TypedArray { .. } => "view",
        ObjectView::DataView => "dataview",
        _ => "",
    }
}

/// Defines the natives on `natives`.
pub fn install(rt: &mut Runtime, natives: Gc) {
    rt.define_function(natives, "parseUrl", 2, |rt, _, args| {
        let href = text(rt, args, 0)?;
        let base = match args.get(1) {
            None | Some(Value::Undefined) => None,
            Some(_) => Some(text(rt, args, 1)?),
        };
        let url = parse_url(&href, base.as_deref());
        Ok(url_parts(rt, url))
    });
    rt.define_function(natives, "setUrl", 3, |rt, _, args| {
        let (href, part, value) = (text(rt, args, 0)?, text(rt, args, 1)?, text(rt, args, 2)?);
        Ok(url_parts(rt, set_url(&href, &part, &value)))
    });
    rt.define_function(natives, "formParse", 1, |rt, _, args| {
        let input = text(rt, args, 0)?;
        let input = input.strip_prefix('?').unwrap_or(&input);
        let pairs = switchy_url::form_urlencoded_parse(input.as_bytes());
        Ok(strings(
            rt,
            pairs.iter().flat_map(|(k, v)| [k.as_str(), v.as_str()]),
        ))
    });
    rt.define_function(natives, "formSerialize", 1, |rt, _, args| {
        let list = rt.list_from_array_like(&args.first().cloned().unwrap_or_default())?;
        let mut flat = Vec::with_capacity(list.len());
        for value in &list {
            let value = rt.to_string(value)?;
            flat.push(rt.string_text(value));
        }
        let (pairs, _) = flat.as_chunks::<2>();
        let text = switchy_url::form_urlencoded_serialize(
            pairs.iter().map(|[k, v]| (k.as_str(), v.as_str())),
        );
        Ok(rt.string_value(&text))
    });
    rt.define_function(natives, "encode", 1, |rt, _, args| {
        let text = text(rt, args, 0)?;
        rt.new_uint8_array(text.as_bytes())
    });
    rt.define_function(natives, "encodingFor", 1, |rt, _, args| {
        let label = text(rt, args, 0)?;
        Ok(encoding_for(&label).map_or(Value::Null, |name| rt.string_value(name)))
    });
    // `(bytes, encoding, fatal, last)`: `[text, pending bytes]`, or `null` for invalid bytes.
    rt.define_function(natives, "decode", 4, |rt, _, args| {
        let bytes = args.first().and_then(|v| rt.view_bytes(v));
        let encoding = text(rt, args, 1)?;
        let flag = |i: usize| args.get(i).is_some_and(|v| matches!(v, Value::Bool(true)));
        let decoded = decode(&bytes.unwrap_or_default(), &encoding, flag(2), flag(3));
        let Some(decoded) = decoded else {
            return Ok(Value::Null);
        };
        let text = rt.string_from_units(&decoded.units);
        let pending = Value::from(u32::try_from(decoded.pending).unwrap_or(0));
        Ok(Value::Object(rt.new_array(vec![text, pending])))
    });
    // Another `SharedArrayBuffer` with the same memory.
    rt.define_function(natives, "shareAgain", 1, |rt, _, args| {
        let shared = args.first().and_then(|value| rt.shared_bytes_of(value));
        shared.map_or(Ok(Value::Undefined), |shared| {
            rt.new_shared_array_buffer(shared)
        })
    });
    rt.define_function(natives, "cloneKind", 1, |rt, _, args| {
        let view = args.first().and_then(|v| rt.object_view(v));
        Ok(rt.string_value(view.as_ref().map_or("", clone_kind)))
    });
}

#[cfg(test)]
mod tests {
    use super::{decode, encoding_for};

    fn text(bytes: &[u8], encoding: &str, last: bool) -> (String, usize) {
        let d = decode(bytes, encoding, false, last).unwrap();
        (String::from_utf16(&d.units).unwrap(), d.pending)
    }

    #[test]
    fn invalid_utf8_becomes_one_replacement_per_maximal_subpart() {
        assert_eq!(text(b"a\xffb", "utf-8", true).0, "a\u{fffd}b");
        assert_eq!(text(b"\xe2\x82z", "utf-8", true).0, "\u{fffd}z");
        assert_eq!(
            text(b"\xed\xa0\x80", "utf-8", true).0,
            "\u{fffd}\u{fffd}\u{fffd}"
        );
        assert!(decode(b"\xff", "utf-8", true, true).is_none());
    }

    #[test]
    fn unfinished_characters_wait_for_more_bytes() {
        assert_eq!(text(b"a\xe2\x82", "utf-8", false), ("a".into(), 2));
        assert_eq!(text(b"a\xe2\x82", "utf-8", true), ("a\u{fffd}".into(), 0));
        assert_eq!(text(b"a\0\x3d\xd8", "utf-16le", false), ("a".into(), 2));
        assert_eq!(
            text(b"a\0\x3d\xd8\x00", "utf-16le", true),
            ("a\u{fffd}".into(), 0)
        );
        assert_eq!(text(b"\xd8\x3d\xde\x00", "utf-16be", true).0, "\u{1f600}");
    }

    #[test]
    fn labels_name_encodings() {
        assert_eq!(encoding_for(" UTF8\n"), Some("utf-8"));
        assert_eq!(encoding_for("latin1"), Some("windows-1252"));
        assert_eq!(encoding_for("utf-7"), None);
        assert_eq!(text(b"\x80\xe9", "windows-1252", true).0, "\u{20ac}\u{e9}");
    }
}
