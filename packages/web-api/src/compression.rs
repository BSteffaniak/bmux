//! What `CompressionStream` and `DecompressionStream` run on: DEFLATE with the framings of the
//! Compression Standard, a bounded piece of output at a time.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, VecDeque};

use switchy_deflate::{Adler32, Crc32, Deflater, Error, Format, Level, StreamInflater};

/// How much input is compressed at a time.
const COMPRESSED_AT_ONCE: usize = 64 * 1024;
/// How much is decompressed at a time: it can become a thousand times as much.
const DECOMPRESSED_AT_ONCE: usize = 512;
/// The most one call gives, apart from what its last piece of input becomes.
const PIECE: usize = 64 * 1024;
/// The most bytes a gzip header may take: names and comments have no limit of their own.
const MAX_HEADER: usize = 64 * 1024;

/// About what a compressor takes: its window, tables and block.
const COMPRESSOR: usize = 512 * 1024;
/// The same for a decompressor.
const DECOMPRESSOR: usize = 192 * 1024;
/// So many bytes more than after the last collection are worth another: only the script heap
/// knows which streams a page forgot.
const WORTH_COLLECTING: usize = 32 * 1024 * 1024;
/// The most that all may take, which only one turn can reach.
const MOST: usize = 256 * 1024 * 1024;

/// Why there is no output.
#[derive(Debug, PartialEq, Eq)]
pub enum Failure {
    /// The data is no compressed data of the format, ends early, or something follows it.
    Data(Error),
    /// All together take too much memory.
    Memory,
}

/// The compressors and decompressors of a page's streams and those of its frames, by handle.
#[derive(Default)]
pub struct Compressions {
    next: Cell<u32>,
    open: RefCell<BTreeMap<u32, Compression>>,
    /// The bytes that all take.
    held: Cell<usize>,
    /// The same after the last collection.
    collected: Cell<usize>,
}

impl Compressions {
    /// A new one, unless `format` is none of the standard's (Brotli is not there).
    pub fn open(&self, is_compressing: bool, format: &str) -> Option<u32> {
        let format = match format {
            "deflate" => Format::Zlib,
            "deflate-raw" => Format::Raw,
            "gzip" => Format::Gzip,
            _ => return None,
        };
        let handle = self.next.get().wrapping_add(1);
        self.next.set(handle);
        let coder = if is_compressing {
            Coder::Deflate(format, None)
        } else {
            Coder::Inflate(Box::new(Decoder::new(format)))
        };
        self.open.borrow_mut().insert(
            handle,
            Compression {
                input: VecDeque::new(),
                failed: None,
                coder,
                weight: 0,
            },
        );
        Some(handle)
    }

    /// Gives `input` to one, and gets its next output and whether there may be more.
    ///
    /// # Errors
    ///
    /// * See [`Failure`]
    pub fn run(&self, handle: u32, input: &[u8], is_end: bool) -> Result<(Vec<u8>, bool), Failure> {
        let mut open = self.open.borrow_mut();
        let Some(one) = open.get_mut(&handle) else {
            return Ok((Vec::new(), false));
        };
        let others = self.held.get() - one.weight;
        if others + one.weight_with(input) > MOST {
            return Err(Failure::Memory);
        }
        let result = one.run(input, is_end);
        one.weight = one.weight_with(&[]);
        self.held.set(others + one.weight);
        result.map_err(Failure::Data)
    }

    /// Lets one go.
    pub fn close(&self, handle: u32) {
        if let Some(one) = self.open.borrow_mut().remove(&handle) {
            self.held.set(self.held.get() - one.weight);
        }
    }

    /// Whether so much is open that it is worth collecting the script heap.
    pub const fn wants_collection(&self) -> bool {
        self.held.get() > self.collected.get().saturating_add(WORTH_COLLECTING)
    }

    /// Notes that garbage was collected and what it held closed.
    pub fn collected(&self) {
        self.collected.set(self.held.get());
    }
}

struct Compression {
    /// What is still to do.
    input: VecDeque<u8>,
    /// What is wrong, while the output before it is given.
    failed: Option<Error>,
    coder: Coder,
    /// The bytes it takes, as `Compressions::held` has them.
    weight: usize,
}

enum Coder {
    /// The compressor is made when there is something to compress, and gone after the end.
    Deflate(Format, Option<Box<Deflater>>),
    Inflate(Box<Decoder>),
}

impl Compression {
    /// About the bytes it takes, or will take with `input`.
    fn weight_with(&self, input: &[u8]) -> usize {
        let coder = match &self.coder {
            Coder::Deflate(_, None) if input.is_empty() => 0,
            Coder::Deflate(..) => COMPRESSOR,
            Coder::Inflate(_) => DECOMPRESSOR,
        };
        coder + self.input.capacity() + input.len()
    }

    fn run(&mut self, input: &[u8], is_end: bool) -> Result<(Vec<u8>, bool), Error> {
        if let Some(error) = self.failed {
            return Err(error);
        }
        self.input.extend(input);
        let mut out = Vec::new();
        while !self.input.is_empty() && out.len() < PIECE {
            let most = match self.coder {
                Coder::Deflate(..) => COMPRESSED_AT_ONCE,
                Coder::Inflate(_) => DECOMPRESSED_AT_ONCE,
            };
            let piece: Vec<u8> = self.input.drain(..most.min(self.input.len())).collect();
            match &mut self.coder {
                Coder::Deflate(format, deflater) => deflater
                    .get_or_insert_with(|| Box::new(Deflater::new(*format, Level::Balanced)))
                    .write(&piece, &mut out),
                Coder::Inflate(decoder) => {
                    if let Err(error) = decoder.push(&piece, &mut out) {
                        self.failed = Some(error);
                        self.input = VecDeque::new();
                        return if out.is_empty() {
                            Err(error)
                        } else {
                            Ok((out, true))
                        };
                    }
                }
            }
        }
        if self.input.is_empty() {
            // Its room, too.
            self.input = VecDeque::new();
        } else {
            return Ok((out, true));
        }
        if is_end {
            match &mut self.coder {
                Coder::Deflate(format, deflater) => deflater
                    .take()
                    .unwrap_or_else(|| Box::new(Deflater::new(*format, Level::Balanced)))
                    .finish(&mut out),
                // What came before the end is given first.
                Coder::Inflate(decoder) if !decoder.is_over() => {
                    return if out.is_empty() {
                        Err(Error::Truncated)
                    } else {
                        Ok((out, true))
                    };
                }
                Coder::Inflate(_) => {}
            }
        }
        Ok((out, false))
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    Header,
    Body,
    Trailer,
    Over,
}

/// Decompresses one stream of `format`. Unlike [`switchy_deflate::Decoder`], which reads what
/// servers send, it refuses whatever follows the stream.
struct Decoder {
    format: Format,
    phase: Phase,
    inflater: StreamInflater,
    /// The beginning of a header or trailer.
    held: Vec<u8>,
    adler: Adler32,
    crc: Crc32,
}

impl Decoder {
    const fn new(format: Format) -> Self {
        Self {
            format,
            phase: match format {
                Format::Raw => Phase::Body,
                _ => Phase::Header,
            },
            inflater: StreamInflater::new(u64::MAX),
            held: Vec::new(),
            adler: Adler32::new(),
            crc: Crc32::new(),
        }
    }

    fn is_over(&self) -> bool {
        self.phase == Phase::Over
    }

    fn push(&mut self, input: &[u8], out: &mut Vec<u8>) -> Result<(), Error> {
        self.held.extend_from_slice(input);
        if self.phase == Phase::Header {
            let Some(length) = header_length(self.format, &self.held)? else {
                return if self.held.len() > MAX_HEADER {
                    Err(Error::InvalidHeader)
                } else {
                    Ok(())
                };
            };
            self.held.drain(..length);
            self.phase = Phase::Body;
        }
        if self.phase == Phase::Body {
            let start = out.len();
            self.inflater.push(&std::mem::take(&mut self.held), out)?;
            match self.format {
                Format::Gzip => self.crc.update(&out[start..]),
                Format::Zlib => self.adler.update(&out[start..]),
                _ => {}
            }
            if !self.inflater.is_done() {
                return Ok(());
            }
            self.held = self.inflater.take_trailing();
            self.phase = Phase::Trailer;
        }
        if self.phase == Phase::Trailer {
            let expected = match self.format {
                Format::Gzip => {
                    // The size modulo 2^32.
                    let size = self.inflater.total_out().to_le_bytes();
                    let mut expected = self.crc.value().to_le_bytes().to_vec();
                    expected.extend_from_slice(&size[..4]);
                    expected
                }
                Format::Zlib => self.adler.value().to_be_bytes().to_vec(),
                _ => Vec::new(),
            };
            if self.held.len() < expected.len() {
                return Ok(());
            }
            let rest = self.held.split_off(expected.len());
            if self.held != expected {
                return Err(Error::ChecksumMismatch);
            }
            self.held = rest;
            self.phase = Phase::Over;
        }
        if self.held.is_empty() {
            Ok(())
        } else {
            Err(Error::TrailingData)
        }
    }
}

/// The length of the header at the start of `bytes`, `None` if it goes on after them.
fn header_length(format: Format, bytes: &[u8]) -> Result<Option<usize>, Error> {
    if format != Format::Gzip {
        let [first, second, ..] = *bytes else {
            return Ok(None);
        };
        let is_valid = first & 0x0f == 8
            && first >> 4 <= 7
            && u16::from_be_bytes([first, second]).is_multiple_of(31)
            && second & 0x20 == 0;
        return if is_valid {
            Ok(Some(2))
        } else {
            Err(Error::InvalidHeader)
        };
    }
    let magic = [0x1f, 0x8b, 8];
    let known = bytes.len().min(magic.len());
    if bytes[..known] != magic[..known] || bytes.get(3).is_some_and(|flags| flags & 0xe0 != 0) {
        return Err(Error::InvalidHeader);
    }
    let Some(&flags) = bytes.get(3) else {
        return Ok(None);
    };
    let mut length = 10;
    if flags & 4 != 0 {
        let Some(extra) = bytes.get(length..length + 2) else {
            return Ok(None);
        };
        length += 2 + usize::from(u16::from_le_bytes([extra[0], extra[1]]));
    }
    // The name of the file, and a comment.
    for flag in [8, 16] {
        if flags & flag != 0 {
            let text = bytes.get(length..).unwrap_or_default();
            let Some(end) = text.iter().position(|byte| *byte == 0) else {
                return Ok(None);
            };
            length += end + 1;
        }
    }
    if flags & 2 != 0 {
        let Some(sum) = bytes.get(length..length + 2) else {
            return Ok(None);
        };
        let mut crc = Crc32::new();
        crc.update(&bytes[..length]);
        if crc.value().to_le_bytes()[..2] != *sum {
            return Err(Error::InvalidHeader);
        }
        length += 2;
    }
    Ok((bytes.len() >= length).then_some(length))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn through(
        is_compressing: bool,
        format: &str,
        input: &[u8],
        at_once: usize,
    ) -> Result<Vec<u8>, Failure> {
        let all = Compressions::default();
        let handle = all.open(is_compressing, format).unwrap();
        let mut out = Vec::new();
        for (piece, is_end) in input
            .chunks(at_once)
            .map(|piece| (piece, false))
            .chain([(&[][..], true)])
        {
            let mut piece = piece;
            loop {
                let (bytes, is_more) = all.run(handle, piece, is_end)?;
                assert!(bytes.len() <= PIECE + 1100 * DECOMPRESSED_AT_ONCE);
                out.extend(bytes);
                piece = &[];
                if !is_more {
                    break;
                }
            }
        }
        Ok(out)
    }

    #[test]
    fn data_survives_every_format_in_pieces_of_any_size() {
        let data: Vec<u8> = (0..300_000_u32)
            .map(|i| (i.wrapping_mul(i) / 7).to_le_bytes()[0])
            .collect();
        for format in ["deflate", "deflate-raw", "gzip"] {
            for data in [&data[..], b"", b"a"] {
                let packed = through(true, format, data, 70_000).unwrap();
                for at_once in [1, 7, 5000, 1 << 20] {
                    assert_eq!(through(false, format, &packed, at_once).unwrap(), data);
                }
                // One byte less or more is no such data.
                assert_eq!(
                    through(false, format, &packed[..packed.len() - 1], 100),
                    Err(Failure::Data(Error::Truncated))
                );
                let longer = [&packed[..], &[0]].concat();
                for at_once in [1, 1 << 20] {
                    assert_eq!(
                        through(false, format, &longer, at_once),
                        Err(Failure::Data(Error::TrailingData))
                    );
                }
            }
        }
    }

    #[test]
    fn what_all_take_is_counted_and_bounded() {
        let packed = through(true, "gzip", &vec![7; 1000], 1000).unwrap();
        let all = Compressions::default();
        let mut open = Vec::new();
        let failure = loop {
            let handle = all.open(false, "gzip").unwrap();
            open.push(handle);
            if let Err(failure) = all.run(handle, &packed[..12], false) {
                break failure;
            }
        };
        assert_eq!(failure, Failure::Memory);
        assert_eq!(open.len(), MOST / DECOMPRESSOR + 1);
        assert!(all.wants_collection());
        all.collected();
        assert!(!all.wants_collection());
        for handle in open {
            all.close(handle);
        }
        assert_eq!(all.held.get(), 0);
        // One that was not used yet takes next to nothing.
        let handle = all.open(true, "gzip").unwrap();
        all.run(handle, b"", false).unwrap();
        assert_eq!(all.held.get(), 0);
        all.run(handle, b"text", false).unwrap();
        assert!(all.held.get() >= COMPRESSOR);
        all.run(handle, b"", true).unwrap();
        assert_eq!(all.held.get(), 0);
    }

    #[test]
    fn a_bomb_comes_in_pieces() {
        // `through` checks how much each call gives.
        let packed = through(true, "gzip", &vec![0; 40 << 20], 1 << 20).unwrap();
        assert!(packed.len() < 100_000);
        assert_eq!(
            through(false, "gzip", &packed, 1 << 20).unwrap().len(),
            40 << 20
        );
    }

    #[test]
    fn headers_with_everything_are_read_and_wrong_ones_refused() {
        let plain = through(true, "gzip", b"text", 10).unwrap();
        let mut full = vec![
            0x1f,
            0x8b,
            8,
            2 | 4 | 8 | 16,
            0,
            0,
            0,
            0,
            0,
            3,
            2,
            0,
            b'x',
            b'y',
        ];
        full.extend(b"name\0comment\0");
        let mut crc = Crc32::new();
        crc.update(&full);
        full.extend(&crc.value().to_le_bytes()[..2]);
        full.extend(&plain[10..]);
        for at_once in [1, 100] {
            assert_eq!(through(false, "gzip", &full, at_once).unwrap(), b"text");
        }
        full[12] = b'z';
        assert_eq!(
            through(false, "gzip", &full, 100),
            Err(Failure::Data(Error::InvalidHeader))
        );
        let endless = [
            &[0x1f, 0x8b, 8, 8, 0, 0, 0, 0, 0, 3][..],
            &vec![b'n'; 100_000],
        ]
        .concat();
        assert_eq!(
            through(false, "gzip", &endless, 1000),
            Err(Failure::Data(Error::InvalidHeader))
        );
        for wrong in [&[0x78, 0x9d][..], &[0x79, 0x9c], &[0x78, 0xbb]] {
            assert_eq!(
                through(false, "deflate", wrong, 100),
                Err(Failure::Data(Error::InvalidHeader))
            );
        }
        assert!(Compressions::default().open(true, "brotli").is_none());
    }
}
