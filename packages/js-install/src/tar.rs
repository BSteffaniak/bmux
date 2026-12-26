//! Reads the files of a gzipped tar archive, one after the other, within bounds.

use std::io::{self, ErrorKind, Read};

use switchy_deflate::{Decoder, Format};

const BLOCK: usize = 512;
/// The most bytes of a header that extends another one.
const MOST_EXTENSION: u64 = 1 << 20;

fn broken<T>(why: &str) -> io::Result<T> {
    Err(io::Error::new(ErrorKind::InvalidData, why.to_string()))
}

/// What gzip packed, as it is read: never more than a bound.
pub struct Unzipped<R> {
    inner: R,
    decoder: Decoder,
    ready: Vec<u8>,
    at: usize,
    ended: bool,
}

impl<R: Read> Unzipped<R> {
    pub fn new(inner: R, most: u64) -> Self {
        Self {
            inner,
            decoder: Decoder::new(Format::Gzip, most),
            ready: Vec::new(),
            at: 0,
            ended: false,
        }
    }
}

impl<R: Read> Read for Unzipped<R> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        // Small steps: one of a hostile archive becomes a thousand times as much.
        let mut packed = [0; 4096];
        while self.at == self.ready.len() && !self.ended {
            self.ready.clear();
            self.at = 0;
            let read = self.inner.read(&mut packed)?;
            let result = if read == 0 {
                self.ended = true;
                self.decoder.finish(&mut self.ready)
            } else {
                self.decoder.push(&packed[..read], &mut self.ready)
            };
            if let Err(error) = result {
                return Err(io::Error::new(ErrorKind::InvalidData, error.to_string()));
            }
        }
        let count = buffer.len().min(self.ready.len() - self.at);
        buffer[..count].copy_from_slice(&self.ready[self.at..self.at + count]);
        self.at += count;
        Ok(count)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    File {
        executable: bool,
    },
    Directory,
    /// Links and devices, which packages cannot have.
    Other,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Entry {
    pub path: String,
    pub kind: Kind,
    pub size: u64,
}

/// The entries of a tar archive.
pub struct Tar<R> {
    inner: R,
    /// Bytes of the last entry that were not read, and those that fill its last block.
    left: u64,
    fill: u64,
}

impl<R: Read> Tar<R> {
    pub const fn new(inner: R) -> Self {
        Self {
            inner,
            left: 0,
            fill: 0,
        }
    }

    /// The next entry. Its contents can then be read from this.
    pub fn next(&mut self) -> io::Result<Option<Entry>> {
        let mut path = None;
        let mut size = None;
        loop {
            io::copy(
                &mut (&mut self.inner).take(self.left + self.fill),
                &mut io::sink(),
            )?;
            (self.left, self.fill) = (0, 0);
            let mut header = [0; BLOCK];
            if !self.block(&mut header)? {
                return Ok(None);
            }
            check(&header)?;
            let own_size = number(&header[124..136])?;
            let kind = header[156];
            let is_extension = matches!(kind, b'x' | b'g' | b'L' | b'K');
            let length = if is_extension {
                own_size
            } else {
                size.unwrap_or(own_size)
            };
            // What has no contents says a size now and then: a link that of its target.
            self.left = if matches!(kind, b'1'..=b'6') {
                0
            } else {
                length
            };
            self.fill = (BLOCK as u64 - self.left % BLOCK as u64) % BLOCK as u64;
            if is_extension {
                if length > MOST_EXTENSION {
                    return broken("a header is too long");
                }
                let mut data = Vec::new();
                self.read_to_end(&mut data)?;
                match kind {
                    b'x' => {
                        for (key, value) in records(&data)? {
                            match key {
                                b"path" => path = Some(text(value)?),
                                b"size" => size = Some(decimal(value)?),
                                _ => {}
                            }
                        }
                    }
                    b'L' => path = Some(text(until_zero(&data))?),
                    _ => {}
                }
                continue;
            }
            let path = match path {
                Some(path) => path,
                None => own_path(&header)?,
            };
            let mode = number(&header[100..108]).unwrap_or(0);
            let kind = match kind {
                0 | b'0' | b'7' if path.ends_with('/') => Kind::Directory,
                0 | b'0' | b'7' => Kind::File {
                    executable: mode & 0o111 != 0,
                },
                b'5' => Kind::Directory,
                b'1'..=b'4' | b'6' => Kind::Other,
                _ => return broken("an entry is of an unknown kind"),
            };
            let size = self.left;
            return Ok(Some(Entry { path, kind, size }));
        }
    }

    /// Reads a block; `false` at the end, which is an empty one or none.
    fn block(&mut self, block: &mut [u8; BLOCK]) -> io::Result<bool> {
        let mut at = 0;
        while at < BLOCK {
            match self.inner.read(&mut block[at..])? {
                0 if at == 0 => return Ok(false),
                0 => return broken("the archive ends too early"),
                read => at += read,
            }
        }
        Ok(block.iter().any(|b| *b != 0))
    }
}

impl<R: Read> Read for Tar<R> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        if self.left == 0 || buffer.is_empty() {
            return Ok(0);
        }
        let most = usize::try_from(self.left).map_or(buffer.len(), |left| left.min(buffer.len()));
        let read = self.inner.read(&mut buffer[..most])?;
        if read == 0 {
            return broken("the archive ends too early");
        }
        self.left -= read as u64;
        Ok(read)
    }
}

fn until_zero(bytes: &[u8]) -> &[u8] {
    let end = bytes.iter().position(|b| *b == 0).unwrap_or(bytes.len());
    &bytes[..end]
}

fn text(bytes: &[u8]) -> io::Result<String> {
    if bytes.contains(&0) {
        return broken("a name has a zero byte");
    }
    std::str::from_utf8(bytes)
        .map(str::to_string)
        .or_else(|_| broken("a name is no UTF-8 text"))
}

fn own_path(header: &[u8; BLOCK]) -> io::Result<String> {
    let name = text(until_zero(&header[..100]))?;
    let prefix = if &header[257..263] == b"ustar\0" {
        text(until_zero(&header[345..500]))?
    } else {
        String::new()
    };
    Ok(if prefix.is_empty() {
        name
    } else {
        format!("{prefix}/{name}")
    })
}

fn check(header: &[u8; BLOCK]) -> io::Result<()> {
    let sum = |byte: fn(u8) -> i64| -> i64 {
        let bytes = header.iter().enumerate();
        bytes
            .map(|(i, b)| {
                if (148..156).contains(&i) {
                    32
                } else {
                    byte(*b)
                }
            })
            .sum()
    };
    let said = i64::try_from(number(&header[148..156])?).unwrap_or(-1);
    // Some old programs added signed bytes.
    if said == sum(i64::from) || said == sum(|b| i64::from(b.cast_signed())) {
        Ok(())
    } else {
        broken("a header is damaged")
    }
}

/// An octal number, or a binary one, whose first bit is set.
fn number(field: &[u8]) -> io::Result<u64> {
    if field[0] & 0x80 != 0 {
        let mut value = u64::from(field[0] & 0x7f);
        for byte in &field[1..] {
            if value >> 55 != 0 {
                return broken("a number is too large");
            }
            value = value << 8 | u64::from(*byte);
        }
        return Ok(value);
    }
    let digits = until_zero(field).trim_ascii();
    digits.iter().try_fold(0u64, |value, digit| match digit {
        b'0'..=b'7' if value >> 60 == 0 => Ok(value << 3 | u64::from(digit - b'0')),
        _ => broken("a number is damaged"),
    })
}

fn decimal(digits: &[u8]) -> io::Result<u64> {
    let value = std::str::from_utf8(digits)
        .ok()
        .and_then(|text| text.parse().ok());
    value.map_or_else(|| broken("a number is damaged"), Ok)
}

/// The records of an extended header: `LENGTH KEY=VALUE\n`.
fn records(mut data: &[u8]) -> io::Result<Vec<(&[u8], &[u8])>> {
    let mut records = Vec::new();
    while !data.is_empty() {
        let space = data.iter().position(|b| *b == b' ');
        let length = space.and_then(|space| {
            let length = usize::try_from(decimal(&data[..space]).ok()?).ok()?;
            (length > space + 1 && length <= data.len()).then_some((space, length))
        });
        let Some((space, length)) = length else {
            return broken("a header is damaged");
        };
        let record = data[space + 1..length].strip_suffix(b"\n");
        let equals = record.and_then(|r| r.iter().position(|b| *b == b'='));
        let (Some(record), Some(equals)) = (record, equals) else {
            return broken("a header is damaged");
        };
        records.push((&record[..equals], &record[equals + 1..]));
        data = &data[length..];
    }
    Ok(records)
}

/// Makes archives for tests.
#[cfg(test)]
pub mod make {
    use switchy_deflate::{Format, Level, compress};

    pub fn header(path: &str, kind: u8, mode: u32, size: usize) -> Vec<u8> {
        let mut header = vec![0; 512];
        header[..path.len()].copy_from_slice(path.as_bytes());
        header[100..107].copy_from_slice(format!("{mode:07o}").as_bytes());
        header[124..135].copy_from_slice(format!("{size:011o}").as_bytes());
        header[156] = kind;
        header[257..265].copy_from_slice(b"ustar\x0000");
        header[148..156].fill(b' ');
        let sum: u32 = header.iter().map(|b| u32::from(*b)).sum();
        header[148..155].copy_from_slice(format!("{sum:06o}\0").as_bytes());
        header
    }

    pub fn entry(path: &str, kind: u8, mode: u32, data: &[u8]) -> Vec<u8> {
        let mut out = header(path, kind, mode, data.len());
        out.extend(data);
        out.resize(out.len().next_multiple_of(512), 0);
        out
    }

    pub fn zip(entries: &[Vec<u8>]) -> Vec<u8> {
        let mut tar = entries.concat();
        tar.extend([0; 1024]);
        compress(Format::Gzip, Level::Fast, &tar)
    }
}

#[cfg(test)]
mod tests {
    use super::make::{entry, header, zip};
    use super::{Kind, Tar, Unzipped, number, records};
    use std::io::Read as _;

    const FILE: Kind = Kind::File { executable: false };

    fn read(archive: &[u8]) -> Result<Vec<(String, Kind, String)>, String> {
        let mut tar = Tar::new(Unzipped::new(archive, 1 << 20));
        let mut found = Vec::new();
        while let Some(entry) = tar.next().map_err(|e| e.to_string())? {
            let mut text = String::new();
            // Every second one is left unread.
            if found.len() % 2 == 0 {
                tar.read_to_string(&mut text).map_err(|e| e.to_string())?;
            }
            found.push((entry.path, entry.kind, text));
        }
        Ok(found)
    }

    #[test]
    fn entries_have_paths_kinds_and_contents() {
        let long = format!("package/{}", "x".repeat(150));
        let extended = format!("{} path={long}\n", long.len() + 10);
        let mut with_prefix = header("b", b'0', 0o644, 0);
        with_prefix[345..348].copy_from_slice(b"p/a");
        with_prefix[148..156].fill(b' ');
        let sum: u32 = with_prefix.iter().map(|b| u32::from(*b)).sum();
        with_prefix[148..155].copy_from_slice(format!("{sum:06o}\0").as_bytes());
        let archive = zip(&[
            entry("package/a", b'0', 0o644, b"one"),
            entry("package/unread", b'0', 0o644, &[b'z'; 600]),
            entry("x", b'x', 0, extended.as_bytes()),
            entry("short", 0, 0o755, b"two"),
            entry("package/d", b'5', 0o755, b""),
            entry("L", b'L', 0, format!("{long}y\0").as_bytes()),
            entry("short", b'0', 0o644, b"three"),
            entry("package/link", b'2', 0, b""),
            entry("g", b'g', 0, b"12 comment=\n"),
            with_prefix,
        ]);
        let file = |path: &str, text: &str| (path.to_string(), FILE, text.to_string());
        assert_eq!(
            read(&archive).unwrap(),
            [
                file("package/a", "one"),
                file("package/unread", ""),
                (
                    long.clone(),
                    Kind::File { executable: true },
                    "two".to_string()
                ),
                ("package/d".to_string(), Kind::Directory, String::new()),
                file(&format!("{long}y"), "three"),
                ("package/link".to_string(), Kind::Other, String::new()),
                file("p/a/b", ""),
            ]
        );
    }

    #[test]
    fn damaged_archives_are_errors() {
        let good = zip(&[entry("package/a", b'0', 0o644, b"one")]);
        assert!(read(&good[..good.len() / 2]).is_err());
        assert!(read(b"no gzip").is_err());
        let mut damaged = entry("package/a", b'0', 0o644, b"one");
        damaged[0] = b'q';
        assert!(read(&zip(&[damaged])).unwrap_err().contains("damaged"));
        // More is promised than there is.
        let short = header("package/a", b'0', 0o644, 5000);
        assert!(read(&zip(&[short])).unwrap_err().contains("too early"));
        let large = entry("package/a", b'0', 0o644, &vec![0; 2 << 20]);
        assert!(read(&zip(&[large])).is_err());
        let huge = header("x", b'x', 0, 9 << 20);
        assert!(read(&zip(&[huge])).unwrap_err().contains("too long"));
        assert!(records(b"5 a=1").is_err() && records(b"99 a=1\n").is_err());
        assert!(records(b"0 a=1\n").is_err() && records(b"x").is_err());
    }

    #[test]
    fn numbers_are_octal_or_binary() {
        assert_eq!(number(b"0000644\0").unwrap(), 0o644);
        assert_eq!(number(b"   644 \0").unwrap(), 0o644);
        assert_eq!(number(&[0x80, 0, 0, 0, 1, 0]).unwrap(), 256);
        assert!(number(b"9\0").is_err() && number(&[0xff; 12]).is_err());
    }
}
