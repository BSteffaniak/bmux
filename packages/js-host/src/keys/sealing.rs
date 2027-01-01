//! RSA that only the owner of the private key reads, with the paddings OAEP and PKCS #1 1.5.
//!
//! With that of 1.5 there is no error for a padding that is none: what comes out then looks
//! random and is made of the key and the bytes, so that nobody learns from it whether a guess
//! was right (Bleichenbacher's attack). The crate does so, as OpenSSL.

use blake2::{Blake2b512, Blake2s256};
use rsa::rand_core::TryCryptoRng;
use rsa::traits::PublicKeyParts as _;
use rsa::{Oaep, Pkcs1v15Encrypt};

use super::signing::with_hash;
use super::{Fault, Key, Private, Public, Result, Secret};
use crate::digests::Hash;

pub enum Hiding {
    Pkcs1,
    /// With the hash, and the label that is for both sides the same.
    Oaep(Hash, Vec<u8>),
}

const fn sealing_fault(error: &rsa::Error) -> Fault {
    match error {
        rsa::Error::MessageTooLong => Fault::LongText,
        rsa::Error::Rng => Fault::NoRandom,
        _ => Fault::Unsupported,
    }
}

const fn opening_fault(error: &rsa::Error) -> Fault {
    match error {
        rsa::Error::Rng => Fault::NoRandom,
        _ => Fault::NotSealed,
    }
}

/// `$body` with `$padding` as what `$hiding` says.
macro_rules! with_padding {
    ($hiding:expr, $padding:ident => $body:expr) => {
        match $hiding {
            Hiding::Pkcs1 => {
                let $padding = Pkcs1v15Encrypt;
                $body
            }
            Hiding::Oaep(Hash::Blake2b512, label) => {
                let $padding = Oaep::<Blake2b512>::new_with_label(label);
                $body
            }
            Hiding::Oaep(Hash::Blake2s256, label) => {
                let $padding = Oaep::<Blake2s256>::new_with_label(label);
                $body
            }
            Hiding::Oaep(hash, label) => with_hash!(hash, D => {
                let $padding = Oaep::<D>::new_with_label(label);
                $body
            }),
        }
    };
}

impl Key {
    pub fn seal(
        &self,
        hiding: Hiding,
        text: &[u8],
        random: &mut impl TryCryptoRng,
    ) -> Result<Vec<u8>> {
        let Public::Rsa(key) = self.public() else {
            return Err(Fault::OtherKey);
        };
        with_padding!(hiding, padding => {
            let sealed = key.encrypt(random, padding, text);
            sealed.map_err(|error| sealing_fault(&error))
        })
    }

    pub fn open(
        &self,
        hiding: Hiding,
        sealed: &[u8],
        random: &mut impl TryCryptoRng,
    ) -> Result<Secret> {
        let Self::Private(Private::Rsa(key)) = self else {
            return Err(Fault::OtherKey);
        };
        // Everybody knows these sizes, so that errors for them tell nothing.
        let modulus = key.n_bytes();
        if sealed.is_empty() {
            return Err(Fault::NoText);
        }
        if sealed.len() > modulus.len() {
            return Err(Fault::LongSealed);
        }
        let mut all = vec![0; modulus.len() - sealed.len()];
        all.extend_from_slice(sealed);
        if all.as_slice() >= &*modulus {
            return Err(Fault::LargeSealed);
        }
        // With random bytes, so that the time it takes tells nothing about the key.
        with_padding!(hiding, padding => {
            let text = key.decrypt_blinded(random, padding, &all);
            text.map(Secret::new).map_err(|error| opening_fault(&error))
        })
    }
}
