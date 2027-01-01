//! Repository signing keys.

use std::io::Write as _;
use std::path::Path;

use iroh_base::{PublicKey, SecretKey};

use crate::error::{Error, Result, io};
use crate::fs;

/// What a person compares when approving a repository's key: 128 bits of the
/// key's SHA-256, in groups of four hexadecimal digits.
#[must_use]
pub fn fingerprint(key: &PublicKey) -> String {
    let digest = switchy_digest::sha256_hex(key.as_bytes());
    let mut text = String::with_capacity(39);
    for (index, digit) in digest.chars().take(32).enumerate() {
        if index > 0 && index % 4 == 0 {
            text.push('-');
        }
        text.push(digit);
    }
    text
}

/// A new key, from the operating system's secure randomness.
///
/// Chosen by this crate's own `simulator` feature, so nothing another crate enables can weaken a
/// real key.
#[cfg(not(feature = "simulator"))]
fn new_key() -> SecretKey {
    SecretKey::generate() // simulation-safe: not in simulations
}

/// A new key, from the run.
#[cfg(feature = "simulator")]
fn new_key() -> SecretKey {
    let mut bytes = [0; 32];
    switchy_random::secure_fill_bytes(&mut bytes).expect("a run always has randomness");
    SecretKey::from_bytes(&bytes)
}

/// Generate a signing key into a new file only its owner can read, and return
/// its public half. The file holds the secret in hexadecimal.
///
/// # Errors
///
/// Fails when the file exists (a key is never replaced) or cannot be written.
pub fn generate_key_file(path: &Path) -> Result<PublicKey> {
    let key = new_key();
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .map_err(io(path))?;
    file.write_all(format!("{}\n", switchy_digest::hex(&key.to_bytes())).as_bytes())
        .and_then(|()| file.sync_all())
        .map_err(io(path))?;
    Ok(key.public())
}

/// Read a signing key written by [`generate_key_file`].
///
/// # Errors
///
/// Fails when the file cannot be read, holds no key or, on Unix, is accessible
/// to other users. No error shows the file's contents.
pub fn read_key_file(path: &Path) -> Result<SecretKey> {
    let mode = fs::mode(path).map_err(io(path))?;
    if mode.is_some_and(|mode| mode & 0o077 != 0) {
        return Err(Error::SigningKey(
            "the signing key file is accessible to other users; make it private (mode 0600)",
        ));
    }
    parse_signing_key(&fs::read_to_string(path).map_err(io(path))?)
}

/// The signing key in `text`, the contents of a key file (a build secret, say).
///
/// # Errors
///
/// Fails when `text` is not 64 hexadecimal digits.
pub fn parse_signing_key(text: &str) -> Result<SecretKey> {
    decode_hex::<32>(text.trim())
        .map(|bytes| SecretKey::from_bytes(&bytes))
        .ok_or(Error::SigningKey("a signing key is 64 hexadecimal digits"))
}

pub fn decode_hex<const N: usize>(text: &str) -> Option<[u8; N]> {
    if text.len() != N * 2 || !text.is_ascii() {
        return None;
    }
    let mut bytes = [0; N];
    for (byte, [high, low]) in bytes.iter_mut().zip(text.as_bytes().as_chunks::<2>().0) {
        let digit = |value: u8| char::from(value).to_digit(16);
        *byte = u8::try_from(digit(*high)? * 16 + digit(*low)?).ok()?;
    }
    Some(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn key_files_are_private_and_never_replaced() {
        let directory = switchy_fs::tempdir().unwrap();
        let path = directory.path().join("key");
        let public = generate_key_file(&path).unwrap();
        assert!(generate_key_file(&path).is_err());
        assert_eq!(read_key_file(&path).unwrap().public(), public);
        assert_eq!(fingerprint(&public).len(), 39);
        if let Some(mode) = fs::mode(&path).unwrap() {
            assert_eq!(mode, 0o600);
            fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
            assert!(read_key_file(&path).is_err());
        }
        let error = parse_signing_key("not-a-secret-value").unwrap_err();
        assert!(!error.to_string().contains("not-a-secret-value"));
    }
}
