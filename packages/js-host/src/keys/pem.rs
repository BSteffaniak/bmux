//! The text form of keys (RFC 7468), with the encryption older files have (RFC 1421).

use std::fmt::Write as _;

use aes::{Aes128, Aes192, Aes256};
use base64ct::{Base64, Encoding as _};
use bmux_wipe::WipeOnDrop;
use cbc::cipher::block_padding::Pkcs7;
use cbc::cipher::{BlockModeDecrypt as _, BlockModeEncrypt as _, KeyIvInit as _};
use des::TdesEde3;
use md5::{Digest as _, Md5};
use rsa::rand_core::TryCryptoRng;

use super::{Fault, Lock, Private, Public, Result, Secret, fill, unsupported, usable};

/// What stands between a beginning and its end.
struct Block<'a> {
    kind: &'a str,
    headers: Vec<(&'a str, &'a str)>,
    /// Without spaces.
    base64: WipeOnDrop<String>,
}

/// The blocks of a text. What is around them is nothing to it.
fn blocks(text: &str) -> Vec<Block<'_>> {
    let text = text.trim_start_matches('\u{feff}');
    let mut lines = text.lines();
    let mut blocks = Vec::new();
    while let Some(line) = lines.next() {
        let Some(kind) = marked(line, "-----BEGIN ") else {
            continue;
        };
        let mut block = Block {
            kind,
            headers: Vec::new(),
            base64: WipeOnDrop::new(String::new()),
        };
        // Enough at once, as what a longer text leaves behind is not wiped.
        block.base64.reserve(text.len());
        for line in lines.by_ref() {
            if line.starts_with("-----") {
                if marked(line, "-----END ") == Some(kind) {
                    blocks.push(block);
                }
                break;
            }
            match line.split_once(':') {
                Some((name, value)) => block.headers.push((name.trim(), value.trim())),
                None => block.base64.extend(line.split_whitespace()),
            }
        }
    }
    blocks
}

fn marked<'a>(line: &'a str, mark: &str) -> Option<&'a str> {
    line.trim_end().strip_prefix(mark)?.strip_suffix("-----")
}

impl Block<'_> {
    fn bytes(&self) -> Result<Secret> {
        Base64::decode_vec(&self.base64)
            .map(Secret::new)
            .map_err(unsupported)
    }

    fn header(&self, name: &str) -> Option<&str> {
        let mut headers = self.headers.iter();
        headers.find_map(|(known, value)| (*known == name).then_some(*value))
    }

    /// The bytes, decrypted if the headers say that they are encrypted.
    fn plain(&self, password: Option<&[u8]>) -> Result<Secret> {
        let bytes = self.bytes()?;
        if !self
            .header("Proc-Type")
            .is_some_and(|kind| kind.ends_with("ENCRYPTED"))
        {
            return Ok(bytes);
        }
        let how = self.header("DEK-Info").and_then(|how| how.split_once(','));
        let (cipher, iv) = how.ok_or(Fault::Unsupported)?;
        let cipher = Cipher::of(cipher).ok_or(Fault::Unsupported)?;
        let iv = unhex(iv.trim()).ok_or(Fault::Unsupported)?;
        cipher.decrypt(usable(password)?, &iv, bytes)
    }

    fn private(&self, password: Option<&[u8]>) -> Option<Result<Private>> {
        Some(match self.kind {
            "PRIVATE KEY" => self.bytes().and_then(|key| Private::of_pkcs8(&key, None)),
            "ENCRYPTED PRIVATE KEY" => self
                .bytes()
                .and_then(|key| Private::of_encrypted(&key, password)),
            "RSA PRIVATE KEY" | "EC PRIVATE KEY" => self
                .plain(password)
                .and_then(|key| Private::of_any(&key, None)),
            _ => return None,
        })
    }

    fn public(&self) -> Option<Result<Public>> {
        let read = match self.kind {
            "PUBLIC KEY" => Public::of_spki,
            "RSA PUBLIC KEY" => Public::of_pkcs1,
            "CERTIFICATE" | "X509 CERTIFICATE" | "TRUSTED CERTIFICATE" => Public::of_certificate,
            _ => return None,
        };
        Some(self.bytes().and_then(|key| read(&key)))
    }
}

/// The first private key of a text.
pub fn private(text: &[u8], password: Option<&[u8]>) -> Result<Private> {
    let text = std::str::from_utf8(text).map_err(unsupported)?;
    let mut keys = blocks(text).into_iter();
    let key = keys.find_map(|block| block.private(password));
    key.unwrap_or(Err(Fault::Unsupported))
}

/// The first public key or certificate of a text, or else that of its first private key.
pub fn public(text: &[u8], password: Option<&[u8]>) -> Result<Public> {
    let text = std::str::from_utf8(text).map_err(unsupported)?;
    let blocks = blocks(text);
    let key = blocks.iter().find_map(Block::public);
    key.unwrap_or_else(|| {
        let key = blocks.iter().find_map(|block| block.private(password));
        Ok(key.unwrap_or(Err(Fault::Unsupported))?.public())
    })
}

/// `bytes` as a text, with lines as long as those of OpenSSL.
pub fn write(kind: &str, headers: &[(&str, &str)], bytes: &[u8]) -> WipeOnDrop<String> {
    let base64 = WipeOnDrop::new(Base64::encode_string(bytes));
    // No more than that, so that none of it stays behind when the text grows.
    let mut text = WipeOnDrop::new(String::with_capacity(base64.len() * 2 + 256));
    let _ = writeln!(text, "-----BEGIN {kind}-----");
    for (name, value) in headers {
        let _ = writeln!(text, "{name}: {value}");
    }
    if !headers.is_empty() {
        text.push('\n');
    }
    let mut rest = base64.as_str();
    while !rest.is_empty() {
        let (line, after) = rest.split_at(rest.len().min(64));
        text.push_str(line);
        text.push('\n');
        rest = after;
    }
    let _ = writeln!(text, "-----END {kind}-----");
    text
}

/// The same with the encryption in the headers.
pub fn write_encrypted(
    kind: &str,
    bytes: &[u8],
    lock: &Lock<'_>,
    random: &mut impl TryCryptoRng,
) -> Result<WipeOnDrop<String>> {
    let cipher = Cipher::of(lock.cipher).ok_or(Fault::NoCipher)?;
    let mut iv = vec![0; cipher.iv_size()];
    fill(random, &mut iv)?;
    let encrypted = cipher.encrypt(usable(Some(lock.password))?, &iv, bytes)?;
    let hex = iv.iter().fold(String::new(), |mut text, byte| {
        let _ = write!(text, "{byte:02X}");
        text
    });
    let how = format!("{},{hex}", cipher.name());
    let headers = [("Proc-Type", "4,ENCRYPTED"), ("DEK-Info", how.as_str())];
    Ok(write(kind, &headers, &encrypted))
}

fn unhex(text: &str) -> Option<Vec<u8>> {
    let digits = text.chars().map(|digit| digit.to_digit(16));
    let digits = digits.collect::<Option<Vec<_>>>()?;
    let bytes = digits.chunks(2).map(|pair| match pair {
        [high, low] => u8::try_from(high * 16 + low).ok(),
        _ => None,
    });
    bytes.collect()
}

/// A cipher that the headers can name.
#[derive(Clone, Copy)]
enum Cipher {
    Aes128,
    Aes192,
    Aes256,
    TripleDes,
}

/// `$body` with `$C` as the type of the cipher.
macro_rules! with_cipher {
    ($cipher:expr, $C:ident => $body:expr) => {
        match $cipher {
            Self::Aes128 => {
                type $C = Aes128;
                $body
            }
            Self::Aes192 => {
                type $C = Aes192;
                $body
            }
            Self::Aes256 => {
                type $C = Aes256;
                $body
            }
            Self::TripleDes => {
                type $C = TdesEde3;
                $body
            }
        }
    };
}

impl Cipher {
    fn of(name: &str) -> Option<Self> {
        Some(match name.to_ascii_lowercase().as_str() {
            "aes-128-cbc" | "aes128" => Self::Aes128,
            "aes-192-cbc" | "aes192" => Self::Aes192,
            "aes-256-cbc" | "aes256" => Self::Aes256,
            "des-ede3-cbc" | "des3" => Self::TripleDes,
            _ => return None,
        })
    }

    const fn name(self) -> &'static str {
        match self {
            Self::Aes128 => "AES-128-CBC",
            Self::Aes192 => "AES-192-CBC",
            Self::Aes256 => "AES-256-CBC",
            Self::TripleDes => "DES-EDE3-CBC",
        }
    }

    const fn iv_size(self) -> usize {
        match self {
            Self::TripleDes => 8,
            _ => 16,
        }
    }

    /// The key, which such files make with MD5: that of what came before, the password and the
    /// first bytes of the IV, until there is enough (`EVP_BytesToKey` of OpenSSL with one round).
    fn key(self, password: &[u8], iv: &[u8]) -> Result<Secret> {
        let size = match self {
            Self::Aes128 => 16,
            Self::Aes192 | Self::TripleDes => 24,
            Self::Aes256 => 32,
        };
        let salt = iv.get(..8).ok_or(Fault::Unsupported)?;
        let mut key = Secret::new(Vec::with_capacity(size + 16));
        while key.len() < size {
            let before = key.len().saturating_sub(16);
            let mut hash = Md5::new();
            hash.update(&key[before..]);
            hash.update(password);
            hash.update(salt);
            key.extend_from_slice(&hash.finalize());
        }
        key.truncate(size);
        Ok(key)
    }

    fn decrypt(self, password: &[u8], iv: &[u8], mut bytes: Secret) -> Result<Secret> {
        let key = self.key(password, iv)?;
        let size = with_cipher!(self, C => {
            let cipher = cbc::Decryptor::<C>::new_from_slices(&key, iv).map_err(unsupported)?;
            let plain = cipher.decrypt_padded::<Pkcs7>(&mut bytes);
            plain.map_err(|_| Fault::WrongPassword)?.len()
        });
        bytes.truncate(size);
        Ok(bytes)
    }

    fn encrypt(self, password: &[u8], iv: &[u8], bytes: &[u8]) -> Result<Vec<u8>> {
        let key = self.key(password, iv)?;
        with_cipher!(self, C => {
            let cipher = cbc::Encryptor::<C>::new_from_slices(&key, iv).map_err(unsupported)?;
            Ok(cipher.encrypt_padded_vec::<Pkcs7>(bytes))
        })
    }
}
