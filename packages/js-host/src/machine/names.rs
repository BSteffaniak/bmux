//! What is asked of servers for names, and how their answers are read (RFC 1035, 2782, 3403, 3596,
//! 6698, 8659). Answers come from others: every length is checked, and nothing here can go on for
//! long.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

/// What comes before the question.
const HEAD: usize = 12;
/// The most bytes of a name, with the lengths of its parts.
const LONGEST_NAME: usize = 255;
const LONGEST_PART: usize = 63;
/// The class of all that is asked: the internet.
const INTERNET: u16 = 1;

/// Kinds of records.
pub mod kind {
    pub const A: u16 = 1;
    pub const NS: u16 = 2;
    pub const CNAME: u16 = 5;
    pub const SOA: u16 = 6;
    pub const PTR: u16 = 12;
    pub const MX: u16 = 15;
    pub const TXT: u16 = 16;
    pub const AAAA: u16 = 28;
    pub const SRV: u16 = 33;
    pub const NAPTR: u16 = 35;
    pub const TLSA: u16 = 52;
    pub const CAA: u16 = 257;

    /// All that are read. Others are left out of an answer.
    pub const ALL: [u16; 12] = [A, NS, CNAME, SOA, PTR, MX, TXT, AAAA, SRV, NAPTR, TLSA, CAA];
}

/// Why there is no answer, with Node's names.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Why {
    NoData,
    BadQuery,
    ServerFailed,
    NotFound,
    NotKnown,
    Refused,
    BadName,
    BadAnswer,
    NoConnection,
    TimeOut,
    NoServer,
}

impl Why {
    pub const fn name(self) -> &'static str {
        match self {
            Self::NoData => "ENODATA",
            Self::BadQuery => "EFORMERR",
            Self::ServerFailed => "ESERVFAIL",
            Self::NotFound => "ENOTFOUND",
            Self::NotKnown => "ENOTIMP",
            Self::Refused => "EREFUSED",
            Self::BadName => "EBADNAME",
            Self::BadAnswer => "EBADRESP",
            Self::NoConnection => "ECONNREFUSED",
            Self::TimeOut => "ETIMEOUT",
            Self::NoServer => "UNKNOWN_ARES_ERROR",
        }
    }
}

/// What a server knows of a name.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Record {
    pub ttl: u32,
    pub data: Data,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Data {
    Address(IpAddr),
    /// One of the kinds that are only a name.
    Name(u16, String),
    /// The numbers and names of an `SOA`, `MX`, `SRV` or `NAPTR`, in their order.
    Several(u16, Vec<Part>),
    Text(Vec<Vec<u8>>),
    Authority {
        flags: u8,
        tag: Vec<u8>,
        value: Vec<u8>,
    },
    Certificate {
        usage: u8,
        selector: u8,
        matching: u8,
        data: Vec<u8>,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Part {
    Number(u32),
    Text(String),
}

/// What a message is to a question.
#[derive(Debug, PartialEq, Eq)]
pub enum Reply {
    /// It answers another one.
    Another,
    /// The answer is too long for a datagram.
    Cut,
    Answer(Result<Vec<Record>, Why>),
}

/// Adds the parts of `name` as they are sent. In it, `\` is before what is meant literally, or
/// before the three digits of a byte.
fn write_name(name: &str, out: &mut Vec<u8>) -> Option<()> {
    let start = out.len();
    let mut part = Vec::new();
    let mut bytes = name.bytes();
    let end = |part: &mut Vec<u8>, out: &mut Vec<u8>| {
        let length = u8::try_from(part.len()).ok()?;
        if part.is_empty() || part.len() > LONGEST_PART {
            return None;
        }
        out.push(length);
        out.append(part);
        Some(())
    };
    while let Some(byte) = bytes.next() {
        match byte {
            // (`.` alone is the root.)
            b'.' if name == "." => {}
            b'.' => end(&mut part, out)?,
            b'\\' => {
                let first = bytes.next()?;
                if first.is_ascii_digit() {
                    let digits = [first, bytes.next()?, bytes.next()?];
                    part.push(std::str::from_utf8(&digits).ok()?.parse().ok()?);
                } else {
                    part.push(first);
                }
            }
            _ if byte.is_ascii_alphanumeric() || b"-_/*".contains(&byte) => part.push(byte),
            _ => return None,
        }
    }
    if !part.is_empty() {
        end(&mut part, out)?;
    }
    out.push(0);
    (out.len() - start <= LONGEST_NAME).then_some(())
}

/// The question with number `id` for what `kind` is known of `name`. `None` if that is no name.
pub fn question(id: u16, name: &str, kind: u16) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(HEAD + name.len() + 6);
    out.extend(id.to_be_bytes());
    // The server is to ask others. One question, and nothing else.
    out.extend([1, 0, 0, 1, 0, 0, 0, 0, 0, 0]);
    write_name(name, &mut out)?;
    out.extend(kind.to_be_bytes());
    out.extend(INTERNET.to_be_bytes());
    Some(out)
}

/// Reads a message, or a part of it, from `at` to `end`.
#[derive(Clone, Copy)]
struct Reader<'a> {
    message: &'a [u8],
    at: usize,
    end: usize,
}

impl<'a> Reader<'a> {
    fn take(&mut self, count: usize) -> Option<&'a [u8]> {
        let end = self.at.checked_add(count).filter(|end| *end <= self.end)?;
        let taken = self.message.get(self.at..end)?;
        self.at = end;
        Some(taken)
    }

    fn byte(&mut self) -> Option<u8> {
        self.take(1)?.first().copied()
    }

    fn short(&mut self) -> Option<u16> {
        Some(u16::from_be_bytes(self.take(2)?.try_into().ok()?))
    }

    fn long(&mut self) -> Option<u32> {
        Some(u32::from_be_bytes(self.take(4)?.try_into().ok()?))
    }

    /// Bytes after their number.
    fn text(&mut self) -> Option<&'a [u8]> {
        let length = self.byte()?;
        self.take(length.into())
    }

    fn rest(&mut self) -> &'a [u8] {
        self.take(self.end.saturating_sub(self.at))
            .unwrap_or_default()
    }

    /// A name. Its end may be in what came before it: each step goes further back than the last,
    /// so that they end, and a name has only so many bytes.
    fn name(&mut self) -> Option<String> {
        let mut name = String::new();
        let mut length = 1;
        // Where this name, or the part that the last step led to, begins.
        let mut start = self.at;
        let mut reader = *self;
        let mut has_left = false;
        loop {
            let first = reader.byte()?;
            match first >> 6 {
                0 if first == 0 => break,
                0 => {
                    let part = reader.take(first.into())?;
                    length += part.len() + 1;
                    if length > LONGEST_NAME {
                        return None;
                    }
                    if !name.is_empty() {
                        name.push('.');
                    }
                    escape(part, &mut name);
                }
                3 => {
                    let to = usize::from(first & 0x3f) << 8 | usize::from(reader.byte()?);
                    if to >= start || to < HEAD {
                        return None;
                    }
                    if !has_left {
                        self.at = reader.at;
                        has_left = true;
                    }
                    // What it leads to may be outside of this record.
                    reader.end = start;
                    reader.at = to;
                    start = to;
                }
                _ => return None,
            }
        }
        if !has_left {
            self.at = reader.at;
        }
        Some(name)
    }
}

/// Adds a part of a name, with `\` before what would mean something else.
fn escape(part: &[u8], out: &mut String) {
    for &byte in part {
        match byte {
            b'.' | b'\\' | b'"' | b'$' | b'(' | b')' | b';' | b'@' => {
                out.push('\\');
                out.push(byte.into());
            }
            b' '..=b'~' => out.push(byte.into()),
            _ => {
                out.push('\\');
                for digit in [byte / 100, byte / 10 % 10, byte % 10] {
                    out.push((b'0' + digit).into());
                }
            }
        }
    }
}

/// Text of a record, whose bytes are characters.
fn plain(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| char::from(*byte)).collect()
}

/// The data of a record of a kind that is known.
fn data(kind: u16, reader: &mut Reader<'_>) -> Option<Data> {
    let several = |parts: Vec<Part>| Data::Several(kind, parts);
    let data = match kind {
        kind::A => {
            let bytes: [u8; 4] = reader.rest().try_into().ok()?;
            Data::Address(Ipv4Addr::from(bytes).into())
        }
        kind::AAAA => {
            let bytes: [u8; 16] = reader.rest().try_into().ok()?;
            Data::Address(Ipv6Addr::from(bytes).into())
        }
        kind::NS | kind::CNAME | kind::PTR => Data::Name(kind, reader.name()?),
        kind::SOA => {
            let mut parts = vec![Part::Text(reader.name()?), Part::Text(reader.name()?)];
            for _ in 0..5 {
                parts.push(Part::Number(reader.long()?));
            }
            several(parts)
        }
        kind::MX => several(vec![
            Part::Number(reader.short()?.into()),
            Part::Text(reader.name()?),
        ]),
        kind::SRV => several(vec![
            Part::Number(reader.short()?.into()),
            Part::Number(reader.short()?.into()),
            Part::Number(reader.short()?.into()),
            Part::Text(reader.name()?),
        ]),
        kind::NAPTR => several(vec![
            Part::Number(reader.short()?.into()),
            Part::Number(reader.short()?.into()),
            Part::Text(plain(reader.text()?)),
            Part::Text(plain(reader.text()?)),
            Part::Text(plain(reader.text()?)),
            Part::Text(reader.name()?),
        ]),
        kind::TXT => {
            let mut all = vec![reader.text()?.to_vec()];
            while reader.at < reader.end {
                all.push(reader.text()?.to_vec());
            }
            Data::Text(all)
        }
        kind::CAA => Data::Authority {
            flags: reader.byte()?,
            tag: reader
                .text()
                .filter(|tag| !tag.is_empty() && tag.iter().all(u8::is_ascii_alphanumeric))?
                .to_vec(),
            value: reader.rest().to_vec(),
        },
        kind::TLSA => Data::Certificate {
            usage: reader.byte()?,
            selector: reader.byte()?,
            matching: reader.byte()?,
            data: reader.rest().to_vec(),
        },
        _ => return None,
    };
    Some(data)
}

/// The answers, `count` of them. Their number may be a lie: each takes bytes, or there is none.
fn records(reader: &mut Reader<'_>, count: u16) -> Option<Vec<Record>> {
    let mut all = Vec::new();
    for _ in 0..count {
        reader.name()?;
        let (kind, class, ttl) = (reader.short()?, reader.short()?, reader.long()?);
        let length = reader.short()?;
        let start = reader.at;
        reader.take(length.into())?;
        let mut inner = Reader {
            at: start,
            end: reader.at,
            ..*reader
        };
        if class == INTERNET && kind::ALL.contains(&kind) {
            let data = data(kind, &mut inner)?;
            all.push(Record { ttl, data });
        }
    }
    Some(all)
}

/// Reads `message` as the answer to `asked`, which [`question`] made.
pub fn read(message: &[u8], asked: &[u8]) -> Reply {
    let mut reader = Reader {
        message,
        at: 0,
        end: message.len(),
    };
    let (Some(id), Some(own)) = (reader.take(2), asked.get(..2)) else {
        return Reply::Another;
    };
    if id != own {
        return Reply::Another;
    }
    let bad = Reply::Answer(Err(Why::BadAnswer));
    let head = (|| {
        Some((
            reader.short()?,
            reader.short()?,
            reader.short()?,
            reader.long()?,
        ))
    })();
    let Some((flags, questions, answers, _)) = head else {
        return bad;
    };
    // It is a question itself, or answers something else than a question.
    if flags & 0xf800 != 0x8000 {
        return Reply::Another;
    }
    let why = match flags & 0xf {
        1 => Some(Why::BadQuery),
        2 => Some(Why::ServerFailed),
        3 => Some(Why::NotFound),
        4 => Some(Why::NotKnown),
        5 => Some(Why::Refused),
        _ => None,
    };
    if questions == 0
        && let Some(why) = why
    {
        // (Some do not repeat what they did not understand.)
        return Reply::Answer(Err(why));
    }
    let question = asked.get(HEAD..).unwrap_or_default();
    let is_same = reader
        .take(question.len())
        .is_some_and(|same| same.eq_ignore_ascii_case(question));
    if questions != 1 || !is_same {
        return if message.len() < HEAD + question.len() {
            bad
        } else {
            Reply::Another
        };
    }
    // (`TC`)
    if flags & 0x0200 != 0 {
        return Reply::Cut;
    }
    if let Some(why) = why {
        return Reply::Answer(Err(why));
    }
    if answers == 0 {
        return Reply::Answer(Err(Why::NoData));
    }
    Reply::Answer(records(&mut reader, answers).ok_or(Why::BadAnswer))
}

#[cfg(test)]
mod tests {
    use super::{Data, Part, Reply, Why, kind, question, read};

    fn hex(text: &str) -> Vec<u8> {
        let digits: Vec<_> = text
            .chars()
            .filter_map(|digit| digit.to_digit(16))
            .map(|digit| u8::try_from(digit).unwrap())
            .collect();
        digits.chunks(2).map(|two| two[0] << 4 | two[1]).collect()
    }

    /// The answer to `asked` with `records`, as many as `count` says.
    fn answer(asked: &[u8], count: u16, records: &[u8]) -> Vec<u8> {
        let mut all = asked.to_vec();
        all[2..4].copy_from_slice(&[0x81, 0x80]);
        all[6..8].copy_from_slice(&count.to_be_bytes());
        all.extend(records);
        all
    }

    fn record(kind: u16, data: &[u8]) -> Vec<u8> {
        let mut all = vec![0xc0, 12];
        all.extend(kind.to_be_bytes());
        all.extend([0, 1, 0, 0, 0, 60]);
        all.extend(u16::try_from(data.len()).unwrap().to_be_bytes());
        all.extend(data);
        all
    }

    fn asked() -> Vec<u8> {
        question(0x1234, "a.example", kind::A).unwrap()
    }

    fn name_of(data: &[u8]) -> Option<String> {
        let asked = asked();
        let reply = read(&answer(&asked, 1, &record(kind::PTR, data)), &asked);
        match reply {
            Reply::Answer(Ok(mut all)) => match all.remove(0).data {
                Data::Name(_, name) => Some(name),
                other => panic!("{other:?}"),
            },
            Reply::Answer(Err(Why::BadAnswer)) => None,
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn questions_are_written() {
        assert_eq!(
            question(0x3617, "MiXed.com", kind::A).unwrap(),
            hex("36170100000100000000000005 4d69586564 03 636f6d 00 0001 0001")
        );
        for (name, sent) in [
            ("", "00"),
            (".", "00"),
            ("x", "017800"),
            ("x.", "017800"),
            (r"a\.b.c", "03612e62016300"),
            (r"\200\\", "02c85c00"),
            ("_a-b/*", "065f612d622f2a00"),
        ] {
            let all = question(1, name, 257).unwrap();
            assert_eq!(all[12..all.len() - 4], hex(sent), "{name}");
            assert_eq!(all[all.len() - 4..], [1, 1, 0, 1]);
        }
        let part = "x".repeat(63);
        let longest = format!("{part}.{part}.{part}.{}", "x".repeat(61));
        assert!(question(1, &longest, 1).is_some());
        for wrong in [
            "a..b",
            ".a",
            "..",
            "a b",
            "a\0",
            "\u{fc}",
            "a\\",
            "\\2",
            "\\300",
            "\\1x2",
            &format!("{part}x"),
            &format!("{longest}x"),
        ] {
            assert!(question(1, wrong, 1).is_none(), "{wrong}");
        }
    }

    #[test]
    fn names_are_read_from_before_them_only() {
        // (The record's data begins at 39; the question's name is at 12.)
        assert_eq!(name_of(&hex("c00c")).unwrap(), "a.example");
        assert_eq!(name_of(&hex("0178c00e")).unwrap(), "x.example");
        assert_eq!(name_of(&hex("00")).unwrap(), "");
        assert_eq!(name_of(&hex("03 2e5c00 00")).unwrap(), r"\.\\\000");
        for wrong in [
            "", "0178", "05", "c0",
            // To itself, after itself, into the head, to what is no name.
            "c027", "0178c027", "0178c029", "c0ff", "ffff", "c000", "c00b", "4000", "8000",
        ] {
            assert_eq!(name_of(&hex(wrong)), None, "{wrong}");
        }
    }

    /// Each name leads to the one before it: a chain of them is too long at some point, and
    /// reading it takes no longer than that.
    #[test]
    fn a_long_chain_of_names_ends() {
        let asked = asked();
        let mut message = answer(&asked, 1000, &record(kind::PTR, &hex("0178c00c")));
        let mut before = 39;
        for _ in 1..1000 {
            let at = message.len() + 12;
            let to = 0xc000 | u16::try_from(before).unwrap();
            let mut data = vec![1, b'x'];
            data.extend(to.to_be_bytes());
            message.extend(record(kind::PTR, &data));
            before = at;
        }
        assert_eq!(read(&message, &asked), Reply::Answer(Err(Why::BadAnswer)));
        message[6..8].copy_from_slice(&100_u16.to_be_bytes());
        let Reply::Answer(Ok(all)) = read(&message, &asked) else {
            panic!("not read");
        };
        let longest = format!("{}a.example", "x.".repeat(100));
        assert_eq!(all[99].data, Data::Name(kind::PTR, longest));
    }

    #[test]
    fn only_the_answer_to_the_question_counts() {
        let asked = asked();
        let right = answer(&asked, 1, &record(kind::A, &[1, 2, 3, 4]));
        assert!(matches!(read(&right, &asked), Reply::Answer(Ok(all)) if all.len() == 1));
        let with = |at: usize, byte: u8| {
            let mut other = right.clone();
            other[at] = byte;
            read(&other, &asked)
        };
        // Another number, no answer, another kind of request.
        for (at, byte) in [(0, 0), (1, 0), (2, 1), (2, 0x89)] {
            assert_eq!(with(at, byte), Reply::Another, "{at}");
        }
        // Another name, kind or class; the same in other letters is the same.
        for (at, byte) in [(13, b'b'), (24, 2), (26, 2)] {
            assert_eq!(with(at, byte), Reply::Another, "{at}");
        }
        assert!(matches!(with(13, b'A'), Reply::Answer(Ok(_))));
        assert_eq!(with(2, 0x83), Reply::Cut);
        assert_eq!(with(3, 0x83), Reply::Answer(Err(Why::NotFound)));
        assert_eq!(with(7, 2), Reply::Answer(Err(Why::BadAnswer)));
        assert_eq!(with(7, 0), Reply::Answer(Err(Why::NoData)));
        assert_eq!(with(5, 2), Reply::Another);
        assert_eq!(
            read(&right[..20], &asked),
            Reply::Answer(Err(Why::BadAnswer))
        );
        assert_eq!(read(&[], &asked), Reply::Another);
    }

    #[test]
    fn data_that_is_too_short_or_too_long_is_an_error() {
        let asked = asked();
        let read_one =
            |kind, data: &str| match read(&answer(&asked, 1, &record(kind, &hex(data))), &asked) {
                Reply::Answer(Ok(all)) => all.into_iter().next().map(|one| one.data),
                Reply::Answer(Err(Why::BadAnswer)) => None,
                other => panic!("{other:?}"),
            };
        for (kind, wrong) in [
            (kind::A, "010203"),
            (kind::A, "0102030405"),
            (kind::AAAA, "01020304"),
            (kind::MX, "0001"),
            (kind::MX, "00"),
            (kind::SRV, "000100020003"),
            (kind::SOA, "0000 00000001 00000002 00000003 00000004 000005"),
            (kind::TXT, ""),
            (kind::TXT, "0541"),
            (kind::NAPTR, "0001 0002 0173 0500"),
            (kind::CAA, "00"),
            (kind::CAA, "0000"),
            (kind::CAA, "00 02 5f5f 41"),
            (kind::TLSA, "0301"),
        ] {
            assert_eq!(read_one(kind, wrong), None, "{kind} {wrong}");
        }
        assert_eq!(
            read_one(kind::MX, "000a c00c"),
            Some(Data::Several(
                kind::MX,
                vec![Part::Number(10), Part::Text("a.example".to_string())]
            ))
        );
        assert_eq!(
            read_one(kind::TXT, "0161 00"),
            Some(Data::Text(vec![b"a".to_vec(), Vec::new()]))
        );
    }

    /// Messages that are changed at random: nothing panics, and what is made of them stays small.
    #[test]
    fn what_is_hostile_does_no_harm() {
        const ROUNDS: u32 = if cfg!(debug_assertions) {
            30_000
        } else {
            400_000
        };
        let asked = asked();
        let mut records = Vec::new();
        for (kind, data) in [
            (kind::A, "01020304"),
            (kind::AAAA, "20010db8000000000000000000000001"),
            (kind::NS, "026e73c00e"),
            (kind::CNAME, "c027"),
            (
                kind::SOA,
                "c00c 0168c00e 00000001 00000002 00000003 00000004 00000005",
            ),
            (kind::MX, "000a c00c"),
            (kind::TXT, "0161 0262 63"),
            (kind::SRV, "0001 0002 0003 c00c"),
            (kind::NAPTR, "0001 0002 0173 0173 0172 c00c"),
            (kind::CAA, "00 05 6973737565 6361"),
            (kind::TLSA, "030101 0908"),
        ] {
            records.extend(record(kind, &hex(data)));
        }
        let right = answer(&asked, 11, &records);
        // (`xorshift`: the same numbers in each run.)
        let mut state = 0x9e37_79b9_7f4a_7c15_u64;
        let mut random = |below: usize| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            usize::try_from(state >> 33).unwrap() % below
        };
        let byte = |number: usize| u8::try_from(number).unwrap();
        let mut answers = 0;
        for _ in 0..ROUNDS {
            let mut message = right.clone();
            // Mostly after the question, as nothing is read if that is another.
            for _ in 0..=random(4) {
                let at = random(message.len());
                message[at] = match random(4) {
                    0 => 0xc0,
                    1 => byte(random(64)),
                    2 => 0xff,
                    _ => byte(random(256)),
                };
            }
            match random(4) {
                0 => message.truncate(random(message.len() + 1)),
                1 => message.extend_from_within(random(message.len())..),
                _ => {}
            }
            if let Reply::Answer(Ok(all)) = read(&message, &asked) {
                answers += 1;
                assert!(all.len() <= message.len() / 11);
                assert!(format!("{all:?}").len() < 200_000);
            }
        }
        assert!(answers > 0);
        // Nothing but noise, too.
        for _ in 0..ROUNDS / 4 {
            let mut message: Vec<_> = (0..random(300)).map(|_| byte(random(256))).collect();
            if message.len() >= asked.len() {
                message[..asked.len()].copy_from_slice(&asked);
                message[2..4].copy_from_slice(&[0x80, 0]);
            }
            read(&message, &asked);
        }
    }
}
