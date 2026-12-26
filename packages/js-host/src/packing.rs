//! Compressing and decompressing for `zlib`: DEFLATE by `zlib-rs`, Brotli by `brotli`, both
//! written in Rust. What is here goes about them as Node does, a bounded piece at a time, so that
//! the caller can stop between two.

use std::panic::{AssertUnwindSafe, catch_unwind};

use brotli::enc::StandardAlloc;
use brotli::enc::backward_references::{BrotliEncoderMode, BrotliEncoderParams};
use brotli::enc::encode::{BrotliEncoderOperation as Operation, BrotliEncoderStateStruct};
use brotli::{BrotliDecompressStream, BrotliResult, BrotliState, SliceWrapper as _};
use zlib_rs::{
    Deflate, DeflateConfig, DeflateError, DeflateFlush, Inflate, InflateError, InflateFlush,
    Method, Status, Strategy,
};

/// The most input and output of one piece. Brotli at its best quality takes about half a second
/// for as much.
const PIECE: usize = 256 * 1024;
/// The output of the first piece, which is often all.
const FIRST: usize = 16 * 1024;

const Z_NEED_DICT: i32 = 2;
const Z_STREAM_ERROR: i32 = -2;
const Z_DATA_ERROR: i32 = -3;
const Z_MEM_ERROR: i32 = -4;
const Z_BUF_ERROR: i32 = -5;

/// `Z_FINISH` and `Z_BLOCK`, as in `constants`; then what they are for Brotli.
const FINISH: u32 = 4;
const BLOCK: u32 = 5;
const BROTLI_FINISH: u32 = 2;
const METADATA: u32 = 3;

const NO_END: &str = "unexpected end of file";

/// What is done, by the numbers in Node's `constants`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Deflate,
    Inflate,
    Gzip,
    Gunzip,
    DeflateRaw,
    InflateRaw,
    Unzip,
    BrotliDecompress,
    BrotliCompress,
}

impl Mode {
    pub const fn of(number: u32) -> Option<Self> {
        Some(match number {
            1 => Self::Deflate,
            2 => Self::Inflate,
            3 => Self::Gzip,
            4 => Self::Gunzip,
            5 => Self::DeflateRaw,
            6 => Self::InflateRaw,
            7 => Self::Unzip,
            8 => Self::BrotliDecompress,
            9 => Self::BrotliCompress,
            _ => return None,
        })
    }
}

/// How it is done. The numbers were checked.
#[derive(Clone, Debug)]
pub struct Options {
    pub mode: Mode,
    /// 8 to 15; 0 for what the data says.
    pub window_bits: u8,
    pub level: i32,
    pub mem_level: i32,
    pub strategy: i32,
    pub dictionary: Vec<u8>,
    /// Those of Brotli, by number.
    pub params: Vec<(u32, u32)>,
}

impl Options {
    /// About how many bytes the state takes for `input` bytes, all there are if it is `whole`.
    /// (That of a Brotli decompressor grows with what it finds: see [`Packer::weight`].)
    pub fn weight(&self, input: usize, whole: bool) -> usize {
        match self.mode {
            Mode::Deflate | Mode::Gzip | Mode::DeflateRaw => {
                let window = 1 << (self.window_bits.max(9) + 2);
                window + (1 << (self.mem_level + 9)) + (64 << 10)
            }
            Mode::Inflate | Mode::Gunzip | Mode::InflateRaw | Mode::Unzip => 48 << 10,
            Mode::BrotliDecompress => 64 << 10,
            Mode::BrotliCompress => {
                let param = |number| {
                    let of = |(name, value): &(u32, u32)| (*name == number).then_some(*value);
                    self.params.iter().rev().find_map(of)
                };
                let large = param(6).is_some_and(|value| value != 0);
                let most = if large { 30 } else { 24 };
                let window: usize = 1 << param(2).unwrap_or(22).clamp(10, most);
                let window = if whole { window.min(input) } else { window };
                // Twice the window and a table; the best qualities have a tree over the window.
                let tree = if param(1).unwrap_or(11) >= 10 { 8 } else { 0 };
                (window * (2 + tree)).saturating_add(2 << 20)
            }
        }
    }
}

/// Why it cannot go on: the number of the error, and a message where there is one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Broken {
    pub number: i32,
    pub message: Option<&'static str>,
}

impl Broken {
    const fn new(number: i32, message: &'static str) -> Self {
        Self {
            number,
            message: Some(message),
        }
    }
}

/// How far [`Packer::advance`] came.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Progress {
    /// There is more to do.
    More,
    /// There is as much output as was wanted, and maybe more to come.
    Full,
    /// The input is used, or nothing that is left of it is wanted.
    Done,
}

type Compressor = BrotliEncoderStateStruct<StandardAlloc>;
type Decompressor = BrotliState<StandardAlloc, StandardAlloc, StandardAlloc>;

enum Work {
    Deflate(Deflate),
    Inflate {
        inflate: Inflate,
        /// What it reads now: for `Unzip` that shows with the first bytes.
        mode: Mode,
        /// How many of the two bytes that gzip starts with were there, for `Unzip`.
        magic: u8,
    },
    Compress(Box<Compressor>),
    Decompress(Box<Decompressor>),
}

/// What one step used and made.
struct Step {
    used: usize,
    made: usize,
    result: Result<(), Broken>,
}

/// Compresses or decompresses what comes piece by piece.
pub struct Packer {
    options: Options,
    /// Made when there is something to do.
    work: Option<Work>,
}

impl Packer {
    pub const fn new(options: Options) -> Self {
        Self {
            options,
            work: None,
        }
    }

    /// Starts anew.
    pub fn reset(&mut self) {
        self.work = None;
    }

    /// Another level and strategy from here on, for what compresses with DEFLATE. The crate can
    /// only change the level of what it has begun, and then goes on with the default strategy.
    pub fn set_params(&mut self, level: i32, strategy: i32) {
        self.options.level = level;
        self.options.strategy = strategy;
        if let Some(Work::Deflate(deflate)) = &mut self.work {
            // What it has was flushed; else only the end of a block could not be written, and
            // the old level stays.
            let _ = deflate.set_level(level);
        }
    }

    /// About how many bytes the state takes.
    pub fn weight(&self) -> usize {
        match &self.work {
            None => 0,
            Some(Work::Decompress(state)) => (64 << 10) + state.ringbuffer.slice().len(),
            Some(_) => self.options.weight(usize::MAX, false),
        }
    }

    /// Does a piece: uses `input` from `at` on and adds to `out`, which gets no longer than
    /// `most`. What `flush` asks for (a number of `constants`) is done once all input is used.
    ///
    /// # Errors
    ///
    /// * The input is broken or ends too early, or the options do not fit.
    pub fn advance(
        &mut self,
        input: &[u8],
        at: &mut usize,
        out: &mut Vec<u8>,
        most: usize,
        flush: u32,
    ) -> Result<Progress, Broken> {
        let rest = input.get(*at..).unwrap_or_default();
        let piece = rest.get(..self.piece(rest.len(), flush)).unwrap_or(rest);
        let is_last = piece.len() == rest.len();
        let start = out.len();
        let room = most.saturating_sub(start);
        let room = room.min(if start == 0 { FIRST } else { PIECE });
        if room == 0 {
            return Ok(Progress::Full);
        }
        out.resize(start + room, 0);
        let into = out.get_mut(start..).unwrap_or_default();
        let flush = if is_last { flush } else { 0 };
        // A flaw in one of the crates must not end more than this.
        let step = catch_unwind(AssertUnwindSafe(|| {
            self.step(piece, into, flush, rest.len())
        }));
        let step = step.unwrap_or(Step {
            used: 0,
            made: 0,
            result: Err(Broken::new(Z_STREAM_ERROR, "Zlib error")),
        });
        *at += step.used;
        out.truncate(start + step.made);
        if step.result.is_err() {
            self.work = None;
        }
        step.result?;
        Ok(if step.made == room {
            if out.len() == most {
                Progress::Full
            } else {
                Progress::More
            }
        } else if !is_last && step.used == piece.len() {
            Progress::More
        } else {
            Progress::Done
        })
    }

    /// How much of `rest` bytes to give at once.
    fn piece(&self, rest: usize, flush: u32) -> usize {
        if self.options.mode == Mode::BrotliCompress && flush == METADATA {
            return rest;
        }
        let is_quick = self.options.mode == Mode::BrotliCompress
            && self
                .options
                .params
                .iter()
                .any(|&(name, value)| name == 1 && value <= 1);
        // These qualities compress each piece by itself.
        rest.min(if is_quick { 16 * PIECE } else { PIECE })
    }

    fn step(&mut self, input: &[u8], out: &mut [u8], flush: u32, expected: usize) -> Step {
        let work = match &mut self.work {
            Some(work) => work,
            none => match start(&self.options, expected) {
                Ok(work) => none.insert(work),
                Err(error) => {
                    return Step {
                        used: 0,
                        made: 0,
                        result: Err(error),
                    };
                }
            },
        };
        match work {
            Work::Deflate(deflate) => pack(deflate, input, out, flush),
            Work::Inflate {
                inflate,
                mode,
                magic,
            } => {
                if *mode == Mode::Unzip {
                    *mode = found(input, magic);
                }
                unpack(inflate, *mode, &self.options, input, out, flush)
            }
            Work::Compress(state) => compress(state, input, out, flush),
            Work::Decompress(state) => decompress(state, input, out, flush),
        }
    }
}

/// What the start of the data says that it is. `Unzip` if there is too little yet.
fn found(input: &[u8], magic: &mut u8) -> Mode {
    for &byte in input.iter().take(2) {
        let wanted = if *magic == 0 { 0x1F } else { 0x8B };
        if byte != wanted {
            return Mode::Inflate;
        }
        *magic += 1;
        if *magic == 2 {
            return Mode::Gunzip;
        }
    }
    Mode::Unzip
}

fn new_inflate(mode: Mode, window_bits: u8) -> Inflate {
    match mode {
        Mode::InflateRaw => Inflate::new(false, window_bits.max(8)),
        Mode::Gunzip => Inflate::new(true, 16 + window_bits),
        // Either.
        Mode::Unzip => Inflate::new(true, 32 + window_bits),
        _ => Inflate::new(true, window_bits),
    }
}

fn start(options: &Options, expected: usize) -> Result<Work, Broken> {
    let no_dictionary = Broken::new(Z_STREAM_ERROR, "Failed to set dictionary");
    let dictionary = options.dictionary.as_slice();
    Ok(match options.mode {
        Mode::Deflate | Mode::Gzip | Mode::DeflateRaw => {
            let bits = i32::from(options.window_bits);
            let mut deflate = Deflate::new_with_config(DeflateConfig {
                level: options.level,
                method: Method::Deflated,
                window_bits: match options.mode {
                    Mode::Gzip => bits + 16,
                    Mode::DeflateRaw => -bits,
                    _ => bits,
                },
                mem_level: options.mem_level,
                strategy: Strategy::try_from(options.strategy).unwrap_or_default(),
            });
            // As in Node, gzip does without: it has no place to say so.
            if options.mode != Mode::Gzip && !dictionary.is_empty() {
                let set = deflate.set_dictionary(dictionary);
                set.map_err(|_| no_dictionary)?;
            }
            Work::Deflate(deflate)
        }
        Mode::Inflate | Mode::Gunzip | Mode::InflateRaw | Mode::Unzip => {
            let mut inflate = new_inflate(options.mode, options.window_bits);
            if options.mode == Mode::InflateRaw && !dictionary.is_empty() {
                let set = inflate.set_dictionary(dictionary);
                set.map_err(|_| no_dictionary)?;
            }
            Work::Inflate {
                inflate,
                mode: options.mode,
                magic: 0,
            }
        }
        Mode::BrotliCompress => {
            let mut state = Compressor::new(StandardAlloc::default());
            // Pieces do not show how much there is.
            if expected > PIECE {
                state.params.size_hint = expected.min(1 << 30);
            }
            for &(name, value) in &options.params {
                set_param(&mut state.params, name, value);
            }
            Work::Compress(Box::new(state))
        }
        Mode::BrotliDecompress => {
            let alloc = StandardAlloc::default;
            let is_large = |&(name, value): &(u32, u32)| name == 1 && value != 0;
            let is_large = options.params.iter().any(is_large);
            let make = if is_large {
                Decompressor::new
            } else {
                Decompressor::new_strict
            };
            Work::Decompress(Box::new(make(alloc(), alloc(), alloc())))
        }
    })
}

/// Sets a parameter by its number. The crate has none for `NPOSTFIX` and `NDIRECT`, which only
/// say how to look for a shorter form. It makes what is out of range the nearest that is not.
fn set_param(params: &mut BrotliEncoderParams, name: u32, value: u32) {
    let number = value.cast_signed();
    match name {
        0 => {
            params.mode = match value {
                1 => BrotliEncoderMode::BROTLI_MODE_TEXT,
                2 => BrotliEncoderMode::BROTLI_MODE_FONT,
                _ => BrotliEncoderMode::BROTLI_MODE_GENERIC,
            }
        }
        1 => params.quality = number,
        2 => params.lgwin = number,
        3 => params.lgblock = number,
        4 => params.disable_literal_context_modeling = number,
        5 => params.size_hint = usize::try_from(value).unwrap_or(usize::MAX),
        6 => params.large_window = value != 0,
        _ => {}
    }
}

/// How many more bytes there are now than there were.
fn grown(now: u64, before: u64) -> usize {
    usize::try_from(now - before).unwrap_or(usize::MAX)
}

/// What the end of a step means: not all that was to be finished may be there.
fn checked(status: Status, made: usize, out: &[u8], flush: u32) -> Result<(), Broken> {
    if status != Status::StreamEnd && flush == FINISH && made < out.len() {
        return Err(Broken::new(Z_BUF_ERROR, NO_END));
    }
    Ok(())
}

fn pack(deflate: &mut Deflate, input: &[u8], out: &mut [u8], flush: u32) -> Step {
    let (read, written) = (deflate.total_in(), deflate.total_out());
    let kind = match flush {
        1 => DeflateFlush::PartialFlush,
        2 => DeflateFlush::SyncFlush,
        3 => DeflateFlush::FullFlush,
        FINISH => DeflateFlush::Finish,
        BLOCK => DeflateFlush::Block,
        _ => DeflateFlush::NoFlush,
    };
    let result = deflate.compress(input, out, kind);
    let made = grown(deflate.total_out(), written);
    let result = result.map_err(|error| Broken {
        number: match error {
            DeflateError::StreamError => Z_STREAM_ERROR,
            DeflateError::DataError => Z_DATA_ERROR,
            DeflateError::MemError => Z_MEM_ERROR,
        },
        message: deflate.error_message(),
    });
    Step {
        used: grown(deflate.total_in(), read),
        made,
        result: result.and_then(|status| checked(status, made, out, flush)),
    }
}

fn unpack(
    inflate: &mut Inflate,
    kind: Mode,
    options: &Options,
    input: &[u8],
    out: &mut [u8],
    flush: u32,
) -> Step {
    let flushing = match flush {
        1..=3 => InflateFlush::SyncFlush,
        FINISH => InflateFlush::Finish,
        BLOCK => InflateFlush::Block,
        _ => InflateFlush::NoFlush,
    };
    let (mut used, mut made) = (0, 0);
    let mut is_asked = false;
    let result = loop {
        let (read, written) = (inflate.total_in(), inflate.total_out());
        let rest = input.get(used..).unwrap_or_default();
        let into = out.get_mut(made..).unwrap_or_default();
        let result = inflate.decompress(rest, into, flushing);
        used += grown(inflate.total_in(), read);
        made += grown(inflate.total_out(), written);
        match result {
            Ok(Status::StreamEnd) => {
                // Another member may follow. Zeros only fill up.
                let next = input.get(used).copied().unwrap_or(0);
                if kind != Mode::Gunzip || next == 0 {
                    break Ok(Status::StreamEnd);
                }
                *inflate = new_inflate(kind, options.window_bits);
            }
            Ok(status) => break Ok(status),
            Err(InflateError::NeedDict { .. }) if !options.dictionary.is_empty() && !is_asked => {
                is_asked = true;
                if inflate.set_dictionary(&options.dictionary).is_err() {
                    break Err(Broken::new(Z_NEED_DICT, "Bad dictionary"));
                }
            }
            Err(InflateError::NeedDict { .. }) => {
                break Err(Broken::new(Z_NEED_DICT, "Missing dictionary"));
            }
            Err(error) => {
                break Err(Broken {
                    number: match error {
                        InflateError::MemError => Z_MEM_ERROR,
                        InflateError::StreamError => Z_STREAM_ERROR,
                        _ => Z_DATA_ERROR,
                    },
                    message: inflate.error_message(),
                });
            }
        }
    };
    Step {
        used,
        made,
        result: result.and_then(|status| checked(status, made, out, flush)),
    }
}

fn compress(state: &mut Compressor, input: &[u8], out: &mut [u8], flush: u32) -> Step {
    let operation = match flush {
        1 => Operation::BROTLI_OPERATION_FLUSH,
        BROTLI_FINISH => Operation::BROTLI_OPERATION_FINISH,
        METADATA => Operation::BROTLI_OPERATION_EMIT_METADATA,
        _ => Operation::BROTLI_OPERATION_PROCESS,
    };
    let (mut left, mut used) = (input.len(), 0);
    let (mut room, mut made) = (out.len(), 0);
    let went = state.compress_stream(
        operation,
        &mut left,
        input,
        &mut used,
        &mut room,
        out,
        &mut made,
        &mut None,
        &mut |_, _, _, _| (),
    );
    let failed = Broken::new(-1, "Compression failed");
    Step {
        used,
        made,
        result: if went { Ok(()) } else { Err(failed) },
    }
}

fn decompress(state: &mut Decompressor, input: &[u8], out: &mut [u8], flush: u32) -> Step {
    let (mut left, mut used) = (input.len(), 0);
    let (mut room, mut made) = (out.len(), 0);
    let result = BrotliDecompressStream(
        &mut left, &mut used, input, &mut room, &mut made, out, &mut 0, state,
    );
    Step {
        used,
        made,
        result: match result {
            BrotliResult::ResultFailure => {
                Err(Broken::new(state.error_code as i32, "Decompression failed"))
            }
            BrotliResult::NeedsMoreInput if flush == BROTLI_FINISH => {
                Err(Broken::new(Z_BUF_ERROR, NO_END))
            }
            _ => Ok(()),
        },
    }
}

/// The CRC-32 of `bytes`, going on from `value`.
pub fn crc32(value: u32, bytes: &[u8]) -> u32 {
    zlib_rs::crc32::crc32(value, bytes)
}
