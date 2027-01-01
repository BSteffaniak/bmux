//! Signatures with the keys: RSA with the paddings of PKCS #1 1.5 and PSS, ECDSA and Ed25519.

use digest::Digest as _;
use ed25519_dalek::Signer as _;
use md5::Md5;
use p256::ecdsa::signature::hazmat::{PrehashSigner as _, PrehashVerifier as _};
use rsa::rand_core::TryCryptoRng;
use rsa::traits::{PublicKeyParts, SignatureScheme};
use rsa::{Pkcs1v15Sign, Pss};
use sha1::Sha1;
use sha2::{Sha224, Sha256, Sha384, Sha512, Sha512_224, Sha512_256};
use sha3::{Sha3_224, Sha3_256, Sha3_384, Sha3_512};

use super::{Fault, Key, Private, Public, Result, unsupported, with_curve};
use crate::digests::Hash;

/// How long the salt of PSS is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Salt {
    Bytes(usize),
    /// As many as the hash has.
    Digest,
    /// As many as there is room for.
    Most,
    /// For signing what there is room for, and for verifying what the signature has.
    Auto,
    /// As many as the hash has, if there is room for them. For verifying the same as `Auto`.
    DigestOrMost,
}

impl Salt {
    /// By the numbers of OpenSSL.
    pub fn of(number: i32) -> Option<Self> {
        Some(match number {
            -1 => Self::Digest,
            -2 => Self::Auto,
            -3 => Self::Most,
            -4 => Self::DigestOrMost,
            _ => Self::Bytes(usize::try_from(number).ok()?),
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Padding {
    Pkcs1,
    Pss(Salt),
}

/// How a signature is made and written. Each kind of key looks at its own part.
#[derive(Clone, Copy, Debug)]
pub struct Manner {
    pub padding: Padding,
    /// ECDSA as two numbers with their full length (IEEE P1363), and not as ASN.1.
    pub plain: bool,
}

/// `$body` with `$D` as the type of the hash, if RSA signs with it.
macro_rules! with_hash {
    ($hash:expr, $D:ident => $body:expr) => {
        with_hash!(@ $hash, $D, $body; Md5 = Md5, Sha1 = Sha1, Sha224 = Sha224, Sha256 = Sha256,
            Sha384 = Sha384, Sha512 = Sha512, Sha512Of224 = Sha512_224, Sha512Of256 = Sha512_256,
            Sha3Of224 = Sha3_224, Sha3Of256 = Sha3_256, Sha3Of384 = Sha3_384, Sha3Of512 = Sha3_512)
    };
    (@ $hash:expr, $D:ident, $body:expr; $($name:ident = $type:ty),*) => {
        match $hash {
            $(Hash::$name => {
                type $D = $type;
                $body
            })*
            _ => Err(Fault::OtherDigest),
        }
    };
}

/// How long the salt may be: what is left beside the hash in a number with one bit less than the
/// key.
fn room_for_salt(key: &impl PublicKeyParts, hash: usize) -> Option<usize> {
    let bits = usize::try_from(key.n().bit_width()).ok()?;
    bits.checked_sub(1)?.div_ceil(8).checked_sub(hash + 2)
}

impl Key {
    /// Signs `digest`, which `hash` has made.
    pub fn sign(
        &self,
        hash: Hash,
        digest: &[u8],
        manner: Manner,
        random: &mut impl TryCryptoRng,
    ) -> Result<Vec<u8>> {
        match self {
            Self::Private(Private::Rsa(key)) => {
                with_hash!(hash, D => match manner.padding {
                    // With random bytes, so that the time it takes tells nothing about the key.
                    Padding::Pkcs1 => key.sign_with_rng(random, Pkcs1v15Sign::new::<D>(), digest),
                    Padding::Pss(salt) => {
                        let size = D::output_size();
                        let most = room_for_salt(key.as_ref(), size).ok_or(Fault::LongSalt)?;
                        let salt = match salt {
                            Salt::Bytes(salt) => salt,
                            Salt::Digest => size,
                            Salt::Most | Salt::Auto => most,
                            Salt::DigestOrMost => size.min(most),
                        };
                        if salt > most {
                            return Err(Fault::LongSalt);
                        }
                        key.sign_with_rng(random, Pss::<D>::new_with_salt(salt), digest)
                    }
                }
                .map_err(|error| match error {
                    rsa::Error::MessageTooLong => Fault::SmallKey,
                    rsa::Error::Rng => Fault::NoRandom,
                    _ => Fault::Unsupported,
                }))
            }
            Self::Private(Private::Ec(key)) => {
                with_curve!(key, key => {
                    let key = curve::ecdsa::SigningKey::from(key);
                    let signature: curve::ecdsa::Signature =
                        key.sign_prehash(digest).map_err(unsupported)?;
                    Ok(if manner.plain {
                        signature.to_bytes().to_vec()
                    } else {
                        signature.to_der().as_bytes().to_vec()
                    })
                })
            }
            _ => Err(Fault::Unsupported),
        }
    }

    /// Whether `signature` is one of `digest`, which `hash` has made.
    pub fn verify(
        &self,
        hash: Hash,
        digest: &[u8],
        signature: &[u8],
        manner: Manner,
    ) -> Result<bool> {
        match self.public() {
            Public::Rsa(key) => with_hash!(hash, D => Ok(match manner.padding {
                Padding::Pkcs1 => key.verify(Pkcs1v15Sign::new::<D>(), digest, signature),
                Padding::Pss(salt) => {
                    let size = D::output_size();
                    let Some(most) = room_for_salt(key.as_ref(), size) else {
                        return Ok(false);
                    };
                    let mut scheme = Pss::<D>::new();
                    scheme.salt_len = match salt {
                        Salt::Bytes(salt) => Some(salt),
                        Salt::Digest => Some(size),
                        Salt::Most => Some(most),
                        Salt::Auto | Salt::DigestOrMost => None,
                    };
                    SignatureScheme::verify(scheme, &key, digest, signature)
                }
            }
            .is_ok())),
            Public::Ec(key) => {
                with_curve!(key, key => {
                    let signature = if manner.plain {
                        curve::ecdsa::Signature::from_slice(signature)
                    } else {
                        curve::ecdsa::Signature::from_der(signature)
                    };
                    let key = curve::ecdsa::VerifyingKey::from(key);
                    Ok(signature.is_ok_and(|signature| key.verify_prehash(digest, &signature).is_ok()))
                })
            }
            Public::Ed25519(_) => Err(Fault::Unsupported),
        }
    }

    /// Signs the bytes themselves, which only Ed25519 does.
    pub fn sign_all(&self, bytes: &[u8]) -> Result<Vec<u8>> {
        match self {
            Self::Private(Private::Ed25519(key)) => Ok(key.sign(bytes).to_bytes().to_vec()),
            _ => Err(Fault::Unsupported),
        }
    }

    pub fn verify_all(&self, bytes: &[u8], signature: &[u8]) -> Result<bool> {
        let Public::Ed25519(key) = self.public() else {
            return Err(Fault::Unsupported);
        };
        let signature = ed25519_dalek::Signature::from_slice(signature);
        Ok(signature.is_ok_and(|signature| {
            ed25519_dalek::Verifier::verify(key.as_ref(), bytes, &signature).is_ok()
        }))
    }
}
