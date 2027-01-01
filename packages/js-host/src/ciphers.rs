//! AES in CBC, CTR and GCM, in as many parts as the script likes.
//!
//! GCM is put together here from CTR and GHASH, as its standard (NIST SP 800-38D) says: the crate
//! `aes-gcm` wants the whole message at once. The tests compare the two.

use aes::{Aes128, Aes192, Aes256};
use bmux_wipe::WipeOnDrop;
use cbc::cipher::block_padding::{Padding as _, Pkcs7};
use cbc::cipher::{
    Array, Block, BlockCipherEncrypt, BlockModeDecrypt, BlockModeEncrypt, KeyInit, KeyIvInit,
    StreamCipher, typenum,
};
use ghash::GHash;
use ghash::universal_hash::UniversalHash as _;
use subtle::ConstantTimeEq as _;

const BLOCK: usize = 16;
type Bytes16 = Array<u8, typenum::U16>;

/// What goes wrong. The script gets its number.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Wrong {
    /// None of that name.
    Name = 1,
    Iv,
    Key,
    /// There are bytes that fill no block.
    Length,
    /// The padding is none, so the key or the bytes are wrong.
    Padding,
    /// There is no tag, or that of other bytes.
    Tag,
    /// More than one key may be used for.
    TooMuch,
}

pub type Result<T> = std::result::Result<T, Wrong>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Cbc,
    Ctr,
    Gcm,
}

/// A cipher by its names.
#[derive(Clone, Copy, Debug)]
pub struct Kind {
    pub mode: Mode,
    /// Of the key, in bytes.
    pub key: usize,
    /// As `getCiphers()` has it, and with another spelling for some.
    pub name: &'static str,
    other: &'static str,
    /// Its name where it describes itself, and its number in OpenSSL.
    pub own_name: &'static str,
    pub number: u32,
}

impl Kind {
    const fn new(
        mode: Mode,
        key: usize,
        names: [&'static str; 2],
        own_name: &'static str,
        number: u32,
    ) -> Self {
        Self {
            mode,
            key,
            name: names[0],
            other: names[1],
            own_name,
            number,
        }
    }

    /// In any case, as OpenSSL.
    pub fn of(name: &str) -> Option<Self> {
        let is_it = |kind: &&Self| {
            name.eq_ignore_ascii_case(kind.name) || name.eq_ignore_ascii_case(kind.other)
        };
        KINDS.iter().find(is_it).copied()
    }

    pub fn of_number(number: u32) -> Option<Self> {
        KINDS.iter().find(|kind| kind.number == number).copied()
    }

    /// Every name there is, in order.
    pub fn names() -> Vec<&'static str> {
        let mut names: Vec<_> = KINDS
            .iter()
            .flat_map(|kind| [kind.name, kind.other])
            .collect();
        names.sort_unstable();
        names.dedup();
        names
    }

    /// Whether it takes a start value with so many bytes.
    pub const fn takes_iv(self, size: usize) -> bool {
        match self.mode {
            Mode::Cbc | Mode::Ctr => size == BLOCK,
            // OpenSSL takes no longer ones.
            Mode::Gcm => size > 0 && size <= 128,
        }
    }
}

const KINDS: [Kind; 9] = [
    Kind::new(Mode::Cbc, 16, ["aes-128-cbc", "aes128"], "aes-128-cbc", 419),
    Kind::new(Mode::Cbc, 24, ["aes-192-cbc", "aes192"], "aes-192-cbc", 423),
    Kind::new(Mode::Cbc, 32, ["aes-256-cbc", "aes256"], "aes-256-cbc", 427),
    Kind::new(Mode::Ctr, 16, ["aes-128-ctr"; 2], "aes-128-ctr", 904),
    Kind::new(Mode::Ctr, 24, ["aes-192-ctr"; 2], "aes-192-ctr", 905),
    Kind::new(Mode::Ctr, 32, ["aes-256-ctr"; 2], "aes-256-ctr", 906),
    Kind::new(
        Mode::Gcm,
        16,
        ["aes-128-gcm", "id-aes128-GCM"],
        "id-aes128-gcm",
        895,
    ),
    Kind::new(
        Mode::Gcm,
        24,
        ["aes-192-gcm", "id-aes192-GCM"],
        "id-aes192-gcm",
        898,
    ),
    Kind::new(
        Mode::Gcm,
        32,
        ["aes-256-gcm", "id-aes256-GCM"],
        "id-aes256-gcm",
        901,
    ),
];

/// Changes bytes where they are: the whole blocks of CBC, or anything with a stream. `false` when
/// the stream is at its end.
trait Turn {
    fn turn(&mut self, bytes: &mut [u8]) -> bool;
}

struct Stream<T>(T);

impl<T: StreamCipher> Turn for Stream<T> {
    fn turn(&mut self, bytes: &mut [u8]) -> bool {
        self.0.try_apply_keystream(bytes).is_ok()
    }
}

struct Encrypting<T>(T);

impl<T: BlockModeEncrypt> Turn for Encrypting<T> {
    fn turn(&mut self, bytes: &mut [u8]) -> bool {
        let (blocks, rest) = Block::<T>::slice_as_chunks_mut(bytes);
        self.0.encrypt_blocks(blocks);
        rest.is_empty()
    }
}

struct Decrypting<T>(T);

impl<T: BlockModeDecrypt> Turn for Decrypting<T> {
    fn turn(&mut self, bytes: &mut [u8]) -> bool {
        let (blocks, rest) = Block::<T>::slice_as_chunks_mut(bytes);
        self.0.decrypt_blocks(blocks);
        rest.is_empty()
    }
}

/// `$wrap` around the `$mode` of AES for the size of the key.
macro_rules! with_aes {
    ($wrap:ident, $mode:ty, $key:expr, $iv:expr) => {{
        type Of<Aes> = $mode;
        with_aes!($key, Aes => {
            let made = Of::<Aes>::new_from_slices($key, $iv).map_err(|_| Wrong::Iv)?;
            Box::new($wrap(made)) as Box<dyn Turn>
        })
    }};
    ($key:expr, $Aes:ident => $body:expr) => {
        match $key.len() {
            16 => {
                type $Aes = Aes128;
                $body
            }
            24 => {
                type $Aes = Aes192;
                $body
            }
            32 => {
                type $Aes = Aes256;
                $body
            }
            _ => return Err(Wrong::Key),
        }
    };
}

/// What GHASH makes of bytes that come in parts.
struct Hashing {
    hash: GHash,
    /// The start of a block.
    rest: WipeOnDrop<Vec<u8>>,
}

impl Hashing {
    fn add(&mut self, mut bytes: &[u8]) {
        if !self.rest.is_empty() {
            let (first, after) = bytes.split_at(bytes.len().min(BLOCK - self.rest.len()));
            self.rest.extend_from_slice(first);
            bytes = after;
            if self.rest.len() < BLOCK {
                return;
            }
            self.close();
        }
        let (blocks, rest) = Bytes16::slice_as_chunks(bytes);
        self.hash.update(blocks);
        self.rest.extend_from_slice(rest);
    }

    /// Fills the block that is not full with zeros.
    fn close(&mut self) {
        self.hash.update_padded(&self.rest);
        self.rest.clear();
    }

    /// The last block: how many bits there were of each.
    fn lengths(&mut self, one: u64, other: u64) {
        let mut block = Bytes16::default();
        // Nothing that long gets here.
        block[..8].copy_from_slice(&one.saturating_mul(8).to_be_bytes());
        block[8..].copy_from_slice(&other.saturating_mul(8).to_be_bytes());
        self.hash.update(&[block]);
    }
}

/// The longest of what GCM encrypts with one start value, 2^39 - 256 bits, and the longest of
/// what it only signs.
const MOST_TEXT: u64 = (1 << 36) - 32;
const MOST_EXTRA: u64 = (1 << 61) - 1;

struct Gcm {
    text: Box<dyn Turn>,
    /// The same stream one block earlier, which is for the tag.
    mask: Box<dyn Turn>,
    hashing: Hashing,
    extra_size: u64,
    text_size: u64,
}

impl Gcm {
    fn start(key: &[u8], iv: &[u8]) -> Result<Self> {
        let mut secret = WipeOnDrop::new([0; BLOCK]);
        with_aes!(key, Aes => {
            let aes = Aes::new_from_slice(key).map_err(|_| Wrong::Key)?;
            aes.encrypt_block((&mut *secret).into());
        });
        let hash = GHash::new((&*secret).into());
        let mut first = [0; BLOCK];
        if iv.len() == 12 {
            first[..12].copy_from_slice(iv);
            first[BLOCK - 1] = 1;
        } else {
            let mut hashing = Hashing {
                hash: hash.clone(),
                rest: WipeOnDrop::new(Vec::new()),
            };
            hashing.hash.update_padded(iv);
            hashing.lengths(0, iv.len() as u64);
            first.copy_from_slice(&hashing.hash.finalize());
        }
        let stream = || Ok(with_aes!(Stream, ctr::Ctr32BE<Aes>, key, &first));
        let (mask, mut text) = (stream()?, stream()?);
        text.turn(&mut *WipeOnDrop::new([0; BLOCK]));
        Ok(Self {
            text,
            mask,
            hashing: Hashing {
                hash,
                rest: WipeOnDrop::new(Vec::with_capacity(BLOCK)),
            },
            extra_size: 0,
            text_size: 0,
        })
    }

    fn add_extra(&mut self, bytes: &[u8]) -> Result<()> {
        let size = self.extra_size.saturating_add(bytes.len() as u64);
        if size > MOST_EXTRA {
            return Err(Wrong::TooMuch);
        }
        self.extra_size = size;
        self.hashing.add(bytes);
        Ok(())
    }

    fn turn(&mut self, bytes: &mut [u8], encrypts: bool) -> Result<()> {
        if bytes.is_empty() {
            return Ok(());
        }
        let size = self.text_size.saturating_add(bytes.len() as u64);
        if size > MOST_TEXT {
            return Err(Wrong::TooMuch);
        }
        if self.text_size == 0 {
            self.hashing.close();
        }
        self.text_size = size;
        if !encrypts {
            self.hashing.add(bytes);
        }
        if !self.text.turn(bytes) {
            return Err(Wrong::TooMuch);
        }
        if encrypts {
            self.hashing.add(bytes);
        }
        Ok(())
    }

    fn tag(mut self) -> [u8; BLOCK] {
        self.hashing.close();
        self.hashing.lengths(self.extra_size, self.text_size);
        let mut tag = self.hashing.hash.finalize().0;
        self.mask.turn(&mut tag);
        tag
    }
}

enum Engine {
    Blocks {
        turn: Box<dyn Turn>,
        /// What fills no block yet, or may be the last one.
        rest: Vec<u8>,
        pads: bool,
    },
    Stream(Box<dyn Turn>),
    Gcm(Box<Gcm>),
}

/// Encrypting or decrypting under way. What is made of the key is wiped at the end; the bytes that
/// go through are not, as the script has them anyway.
pub struct Ciphering {
    engine: Engine,
    encrypts: bool,
}

impl Ciphering {
    pub fn start(kind: Kind, key: &[u8], iv: &[u8], encrypts: bool) -> Result<Self> {
        if !kind.takes_iv(iv.len()) {
            return Err(Wrong::Iv);
        }
        if key.len() != kind.key {
            return Err(Wrong::Key);
        }
        let engine = match kind.mode {
            Mode::Cbc => Engine::Blocks {
                turn: if encrypts {
                    with_aes!(Encrypting, cbc::Encryptor<Aes>, key, iv)
                } else {
                    with_aes!(Decrypting, cbc::Decryptor<Aes>, key, iv)
                },
                rest: Vec::with_capacity(BLOCK),
                pads: true,
            },
            Mode::Ctr => Engine::Stream(with_aes!(Stream, ctr::Ctr128BE<Aes>, key, iv)),
            Mode::Gcm => Engine::Gcm(Box::new(Gcm::start(key, iv)?)),
        };
        Ok(Self { engine, encrypts })
    }

    /// Whether the last block is filled up, which it is unless this is called with `false`.
    pub const fn pad(&mut self, does: bool) {
        if let Engine::Blocks { pads, .. } = &mut self.engine {
            *pads = does;
        }
    }

    /// Bytes that the tag is for too, but which are not encrypted. Only for GCM, and only before
    /// the others.
    pub fn add_extra(&mut self, bytes: &[u8]) -> Result<()> {
        match &mut self.engine {
            Engine::Gcm(gcm) => gcm.add_extra(bytes),
            _ => Err(Wrong::Tag),
        }
    }

    /// What is known of the result after these bytes.
    pub fn update(&mut self, mut bytes: Vec<u8>) -> Result<Vec<u8>> {
        match &mut self.engine {
            Engine::Blocks { turn, rest, pads } => {
                // Where they are, so that large ones are not copied twice.
                bytes.splice(..0, rest.drain(..));
                // What may be the last block has to wait, as the end of it may be padding.
                let waits = !self.encrypts && *pads;
                let size = (bytes.len() - usize::from(waits && !bytes.is_empty())) / BLOCK * BLOCK;
                rest.extend_from_slice(&bytes[size..]);
                bytes.truncate(size);
                turn.turn(&mut bytes);
                Ok(bytes)
            }
            Engine::Stream(stream) => {
                if stream.turn(&mut bytes) {
                    Ok(bytes)
                } else {
                    Err(Wrong::TooMuch)
                }
            }
            Engine::Gcm(gcm) => gcm.turn(&mut bytes, self.encrypts).map(|()| bytes),
        }
    }

    /// The end of the result, and the tag of what was encrypted with GCM. `tag` is what the one
    /// of decrypted bytes has to be.
    pub fn finish(self, tag: Option<&[u8]>) -> Result<(Vec<u8>, Option<[u8; BLOCK]>)> {
        let nothing = Vec::new();
        match self.engine {
            Engine::Blocks {
                mut turn,
                mut rest,
                pads,
            } => {
                let size = rest.len();
                if self.encrypts && pads {
                    rest.resize(BLOCK, 0);
                    Pkcs7::raw_pad(&mut rest, size);
                } else if size % BLOCK != 0 || (pads && size == 0) {
                    return Err(Wrong::Length);
                }
                turn.turn(&mut rest);
                if !self.encrypts && pads {
                    let size = Pkcs7::raw_unpad(&rest).map_err(|_| Wrong::Padding)?.len();
                    rest.truncate(size);
                }
                Ok((rest, None))
            }
            Engine::Stream(_) => Ok((nothing, None)),
            Engine::Gcm(gcm) => {
                let made = gcm.tag();
                if self.encrypts {
                    return Ok((nothing, Some(made)));
                }
                let tag = tag.filter(|tag| is_tag_size(tag.len())).ok_or(Wrong::Tag)?;
                if bool::from(made[..tag.len()].ct_eq(tag)) {
                    Ok((nothing, None))
                } else {
                    Err(Wrong::Tag)
                }
            }
        }
    }
}

/// Of GCM.
pub const fn is_tag_size(size: usize) -> bool {
    matches!(size, 4 | 8 | 12..=16)
}

#[cfg(test)]
mod tests;
