// The fixture record format and input helpers shared by the fixture generator
// (tools/toml-reference) and `tests/fixtures.rs`.
//
// A record file is a sequence of cases:
//
//     === <case name>
//     <section name> <byte length>
//     <bytes>
//
// Sections hold the outputs an implementation produced for the case (a parse result, an
// error message, written TOML...).

use std::fmt::Write as _;

#[derive(Default)]
pub struct Records {
    pub text: String,
}

impl Records {
    pub fn case(&mut self, name: &str) {
        let _ = writeln!(self.text, "=== {name}");
    }

    pub fn section(&mut self, name: &str, body: &str) {
        let _ = writeln!(self.text, "{name} {}", body.len());
        self.text.push_str(body);
        self.text.push('\n');
    }
}

/// Parses a record file into `(case, [(section, body)])`.
pub fn parse_records(text: &str) -> Vec<(String, Vec<(String, String)>)> {
    let mut cases: Vec<(String, Vec<(String, String)>)> = Vec::new();
    let mut rest = text;
    while !rest.is_empty() {
        let (line, after) = rest.split_once('\n').expect("records end lines");
        if let Some(name) = line.strip_prefix("=== ") {
            cases.push((name.to_owned(), Vec::new()));
            rest = after;
            continue;
        }
        let (section, len) = line.rsplit_once(' ').expect("section header");
        let len: usize = len.parse().expect("section length");
        let body = &after[..len];
        cases
            .last_mut()
            .expect("sections follow a case")
            .1
            .push((section.to_owned(), body.to_owned()));
        rest = &after[len + 1..];
    }
    cases
}

/// FNV-1a: a compact, dependency-free fingerprint for the many mutation outputs.
pub fn fingerprint(text: &str) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in text.bytes() {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    format!("{hash:016x}")
}

/// Characters mutations insert: everything with meaning in TOML, plus some text.
const PALETTE: &[char] = &[
    '"', '\'', '[', ']', '{', '}', '=', ',', '.', '#', '\n', '\r', '\t', ' ', '_', '-', '+', '0',
    '1', '9', 'a', 'e', 'f', 'i', 'n', 'x', 'o', 'b', 't', 'u', 'z', 'T', 'Z', ':', '\\', 'é',
    '\u{7}', '\u{7f}',
];

/// One deterministic edit of `text` for mutation `index`: delete, insert, duplicate or swap
/// characters. Always valid UTF-8.
pub fn mutate(text: &str, index: u64) -> String {
    let mut state = index.wrapping_add(1).wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
    let mut next = || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state
    };
    let chars: Vec<char> = text.chars().collect();
    let mut out = chars.clone();
    let len = chars.len() as u64;
    let edits = 1 + next() % 3;
    for _ in 0..edits {
        let len_now = out.len() as u64;
        let pos = if len_now == 0 {
            0
        } else {
            (next() % len_now) as usize
        };
        match next() % 4 {
            0 if !out.is_empty() => {
                out.remove(pos);
            }
            1 if len > 0 => {
                let start = (next() % len) as usize;
                let span = 1 + (next() % 12) as usize;
                let piece: Vec<char> = chars[start..(start + span).min(chars.len())].to_vec();
                for (offset, c) in piece.into_iter().enumerate() {
                    out.insert((pos + offset).min(out.len()), c);
                }
            }
            2 if out.len() > 1 => {
                let other = (next() % len_now) as usize;
                out.swap(pos, other);
            }
            _ => {
                let c = PALETTE[(next() % PALETTE.len() as u64) as usize];
                out.insert(pos.min(out.len()), c);
            }
        }
    }
    out.into_iter().collect()
}

/// Mutations per corpus document.
pub const MUTATIONS: u64 = 24;

/// Escapes text for value dumps: printable ASCII except `"` and `\` as is.
pub fn escape(text: &str) -> String {
    let mut out = String::new();
    for c in text.chars() {
        if (' '..='~').contains(&c) && c != '"' && c != '\\' {
            out.push(c);
        } else {
            let _ = write!(out, "\\u{{{:x}}}", u32::from(c));
        }
    }
    out
}
