//! Keys with a private and a public half, by the crates of `RustCrypto` and `dalek`: reading and
//! writing them. Nothing here computes with them itself; what signs is in `signing`.
//!
//! What is private is wiped when it is dropped.

mod pem;
pub mod sealing;
pub mod signing;

use std::io;

use bmux_wipe::WipeOnDrop;
use ed25519_dalek::SigningKey;
use p256::elliptic_curve::Generate;
use p256::elliptic_curve::sec1::ToSec1Point as _;
use pkcs8::der::asn1::{AnyRef, OctetStringRef, UintRef};
use pkcs8::der::{Decode as _, Encode as _};
use pkcs8::pkcs5::pbes2;
use pkcs8::{
    EncodePrivateKey as _, EncodePublicKey as _, EncryptedPrivateKeyInfoRef, ObjectIdentifier,
    PrivateKeyInfoRef, SubjectPublicKeyInfoRef,
};
use rsa::pkcs1::{
    EncodeRsaPrivateKey as _, EncodeRsaPublicKey as _, RsaPrivateKeyRef, RsaPublicKeyRef,
};
use rsa::rand_core::TryCryptoRng;
use rsa::traits::PublicKeyParts as _;
use sec1::{EcParameters, EcPrivateKey};
use x509_cert::Certificate;

/// Bytes nobody may find in memory later.
pub type Secret = WipeOnDrop<Vec<u8>>;

const RSA: ObjectIdentifier = ObjectIdentifier::new_unwrap("1.2.840.113549.1.1.1");
const EC: ObjectIdentifier = ObjectIdentifier::new_unwrap("1.2.840.10045.2.1");
const ED25519: ObjectIdentifier = ObjectIdentifier::new_unwrap("1.3.101.112");

/// The sizes of RSA keys in bits, as OpenSSL has them.
const RSA_SIZES: std::ops::RangeInclusive<usize> = 512..=16384;

/// The longest password, as with OpenSSL.
const LONGEST_PASSWORD: usize = 1024;

/// Why there is no key, or nothing made with it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fault {
    /// No key that is known here.
    Unsupported = 1,
    /// It is encrypted, and there is no password.
    NoPassword,
    /// The password is not the right one.
    WrongPassword,
    /// The password is longer than any may be.
    LongPassword,
    /// The key cannot be written in that form.
    OtherForm,
    /// There is no cipher of that name for keys.
    NoCipher,
    /// The hash is not one for signatures with this key.
    OtherDigest,
    /// The key is too small for the hash.
    SmallKey,
    /// The key is too small for the hash and the salt.
    LongSalt,
    /// The system has no random bytes.
    NoRandom,
    /// None is made that small.
    SmallModulus,
    /// None is made that large.
    LargeModulus,
    /// None is made with that exponent.
    OtherExponent,
    /// Keys of this kind do not do that.
    OtherKey,
    /// The key is too small to encrypt that much.
    LongText,
    /// There is nothing to decrypt.
    NoText,
    /// It is longer than the key.
    LongSealed,
    /// As a number it is not smaller than the key.
    LargeSealed,
    /// It was not encrypted for this key, or not in this way.
    NotSealed,
}

type Result<T> = std::result::Result<T, Fault>;

/// How the bytes of a key are written.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Form {
    Pem,
    Pkcs8,
    /// That of RSA and that of elliptic curves, which are told apart by what is in them.
    Pkcs1,
    Sec1,
    Spki,
}

impl Form {
    pub fn of(name: &str) -> Option<Self> {
        Some(match name {
            "pem" => Self::Pem,
            "pkcs8" => Self::Pkcs8,
            "pkcs1" => Self::Pkcs1,
            "sec1" => Self::Sec1,
            "spki" => Self::Spki,
            _ => return None,
        })
    }
}

/// Keys of the curves of NIST that are known here.
pub enum Curves<A, B, C> {
    P256(A),
    P384(B),
    P521(C),
}

/// `$body` with `$key` as the key of `$of`, and `curve` as the crate of its curve.
macro_rules! with_curve {
    ($of:expr, $key:ident => $body:expr) => {
        match $of {
            $crate::keys::Curves::P256($key) => {
                #[allow(unused_imports)] // Not every body asks for it.
                use p256 as curve;
                $body
            }
            $crate::keys::Curves::P384($key) => {
                #[allow(unused_imports)] // Not every body asks for it.
                use p384 as curve;
                $body
            }
            $crate::keys::Curves::P521($key) => {
                #[allow(unused_imports)] // Not every body asks for it.
                use p521 as curve;
                $body
            }
        }
    };
}
use with_curve;

/// The same for each curve, which then is the one of the result.
macro_rules! map_curve {
    ($of:expr, $key:ident => $body:expr) => {
        match $of {
            Curves::P256($key) => Curves::P256($body),
            Curves::P384($key) => Curves::P384($body),
            Curves::P521($key) => Curves::P521($body),
        }
    };
}

pub type Curve = Curves<(), (), ()>;
type EcPrivate = Curves<p256::SecretKey, p384::SecretKey, p521::SecretKey>;
type EcPublic = Curves<p256::PublicKey, p384::PublicKey, p521::PublicKey>;

impl<A, B, C> Curves<A, B, C> {
    /// The name OpenSSL has for it.
    const fn name(&self) -> &'static str {
        match self {
            Self::P256(_) => "prime256v1",
            Self::P384(_) => "secp384r1",
            Self::P521(_) => "secp521r1",
        }
    }

    /// How many bytes a coordinate has.
    const fn width(&self) -> usize {
        match self {
            Self::P256(_) => 32,
            Self::P384(_) => 48,
            Self::P521(_) => 66,
        }
    }
}

impl Curve {
    fn of_id(id: ObjectIdentifier) -> Option<Self> {
        [
            ("1.2.840.10045.3.1.7", Self::P256(())),
            ("1.3.132.0.34", Self::P384(())),
            ("1.3.132.0.35", Self::P521(())),
        ]
        .into_iter()
        .find_map(|(known, curve)| (id == ObjectIdentifier::new_unwrap(known)).then_some(curve))
    }

    /// By its name in JSON.
    fn of(name: &str) -> Option<Self> {
        Some(match name {
            "P-256" => Self::P256(()),
            "P-384" => Self::P384(()),
            "P-521" => Self::P521(()),
            _ => return None,
        })
    }
}

/// The half that signs.
pub enum Private {
    Rsa(Box<rsa::PrivateKey>),
    Ec(EcPrivate),
    Ed25519(Box<SigningKey>),
}

/// The half that verifies.
pub enum Public {
    Rsa(Box<rsa::PublicKey>),
    Ec(EcPublic),
    Ed25519(Box<ed25519_dalek::VerifyingKey>),
}

/// A key a script has.
pub enum Key {
    Private(Private),
    Public(Public),
}

/// What is known about a key without any secret.
pub struct About {
    pub kind: &'static str,
    pub curve: Option<&'static str>,
    /// Of the modulus.
    pub bits: u32,
    pub exponent: Vec<u8>,
}

/// What encrypts a written key.
pub struct Lock<'a> {
    pub cipher: &'a str,
    pub password: &'a [u8],
}

fn unsupported<E>(_: E) -> Fault {
    Fault::Unsupported
}

impl Key {
    /// The private key in `bytes`.
    pub fn read_private(bytes: &[u8], form: Form, password: Option<&[u8]>) -> Result<Self> {
        let key = match form {
            Form::Pem => pem::private(bytes, password),
            Form::Pkcs8 => Private::of_pkcs8(bytes, password),
            Form::Pkcs1 | Form::Sec1 => Private::of_any(bytes, password),
            Form::Spki => Err(Fault::Unsupported),
        };
        key.map(Self::Private)
    }

    /// The public key in `bytes`, or that of the private key or certificate in them.
    pub fn read_public(bytes: &[u8], form: Form, password: Option<&[u8]>) -> Result<Self> {
        let key = match form {
            Form::Pem => pem::public(bytes, password),
            Form::Spki => Public::of_spki(bytes),
            Form::Pkcs1 => Public::of_pkcs1(bytes)
                .or_else(|_| Private::of_any(bytes, password).map(|key| key.public())),
            Form::Pkcs8 | Form::Sec1 => {
                Self::read_private(bytes, form, password).map(|key| key.public())
            }
        };
        key.map(Self::Public)
    }

    /// The half that everyone may know.
    pub fn public(&self) -> Public {
        match self {
            Self::Private(key) => key.public(),
            Self::Public(key) => key.copy(),
        }
    }

    pub fn about(&self) -> About {
        self.public().about()
    }

    /// Whether the other one has the same public half.
    pub fn is_pair_of(&self, other: &Self) -> bool {
        let [one, other] = [self, other].map(|key| key.public().to_spki());
        one.is_ok() && one == other
    }

    /// Its bytes as `form` has them, encrypted with `lock`.
    pub fn write(
        &self,
        form: Form,
        lock: Option<&Lock<'_>>,
        random: &mut impl TryCryptoRng,
    ) -> Result<Secret> {
        match (self, form) {
            (Self::Private(key), Form::Pkcs8) => {
                let bytes = key.to_pkcs8()?;
                match lock {
                    Some(lock) => lock.encrypt(&bytes, random),
                    None => Ok(bytes),
                }
            }
            (Self::Private(Private::Rsa(key)), Form::Pkcs1) => {
                let bytes = key.to_pkcs1_der().map_err(unsupported)?;
                Ok(Secret::new(bytes.as_bytes().to_vec()))
            }
            (Self::Private(Private::Ec(key)), Form::Sec1) => with_curve!(key, key => {
                let bytes = key.to_sec1_der().map_err(unsupported)?;
                Ok(Secret::new(bytes.to_vec()))
            }),
            (Self::Public(key), Form::Spki) => key.to_spki().map(Secret::new),
            (Self::Public(Public::Rsa(key)), Form::Pkcs1) => {
                let bytes = key.to_pkcs1_der().map_err(unsupported)?;
                Ok(Secret::new(bytes.as_bytes().to_vec()))
            }
            _ => Err(Fault::OtherForm),
        }
    }

    /// The same as text.
    pub fn write_pem(
        &self,
        form: Form,
        lock: Option<&Lock<'_>>,
        random: &mut impl TryCryptoRng,
    ) -> Result<WipeOnDrop<String>> {
        let kind = match (self, form, lock) {
            (Self::Private(_), Form::Pkcs8, None) => "PRIVATE KEY",
            (Self::Private(_), Form::Pkcs8, Some(_)) => "ENCRYPTED PRIVATE KEY",
            (Self::Private(_), Form::Pkcs1, _) => "RSA PRIVATE KEY",
            (Self::Private(_), Form::Sec1, _) => "EC PRIVATE KEY",
            (Self::Public(_), Form::Pkcs1, _) => "RSA PUBLIC KEY",
            _ => "PUBLIC KEY",
        };
        // The other private forms have their encryption in the text.
        if let Some(lock) = lock.filter(|_| form != Form::Pkcs8) {
            let bytes = self.write(form, None, random)?;
            return pem::write_encrypted(kind, &bytes, lock, random);
        }
        Ok(pem::write(kind, &[], &self.write(form, lock, random)?))
    }

    /// Its numbers in the order in which JSON has them: for RSA `n`, `e`, `d`, `p`, `q`, `dp`,
    /// `dq`, `qi`, for others `x`, `y`, `d`, of which Ed25519 has no `y`.
    pub fn parts(&self) -> Result<Vec<Secret>> {
        let secret = |bytes: &[u8]| Secret::new(bytes.to_vec());
        let number = |number: &UintRef<'_>| secret(number.as_bytes());
        Ok(match self {
            Self::Public(Public::Rsa(key)) => vec![secret(&key.n_bytes()), secret(&key.e_bytes())],
            Self::Private(Private::Rsa(key)) => {
                let bytes = key.to_pkcs1_der().map_err(unsupported)?;
                let key = RsaPrivateKeyRef::from_der(bytes.as_bytes()).map_err(unsupported)?;
                [
                    &key.modulus,
                    &key.public_exponent,
                    &key.private_exponent,
                    &key.prime1,
                    &key.prime2,
                    &key.exponent1,
                    &key.exponent2,
                    &key.coefficient,
                ]
                .map(number)
                .into()
            }
            Self::Public(Public::Ec(key)) => point_parts(key),
            Self::Private(Private::Ec(key)) => {
                let mut parts = point_parts(&map_curve!(key, key => key.public_key()));
                parts.push(with_curve!(key, key => secret(&key.to_bytes())));
                parts
            }
            Self::Public(Public::Ed25519(key)) => vec![secret(key.as_bytes())],
            Self::Private(Private::Ed25519(key)) => {
                vec![
                    secret(key.verifying_key().as_bytes()),
                    secret(key.as_bytes()),
                ]
            }
        })
    }

    /// RSA of its numbers in the same order: a private one when there are all eight.
    pub fn of_rsa_parts(parts: &[Secret]) -> Result<Self> {
        let numbers = parts.iter().map(|bytes| UintRef::new(bytes));
        let numbers = numbers.collect::<std::result::Result<Vec<_>, _>>();
        match numbers.map_err(unsupported)?[..] {
            [modulus, public_exponent] => {
                let key = RsaPublicKeyRef {
                    modulus,
                    public_exponent,
                };
                Public::of_rsa(&key).map(Self::Public)
            }
            [
                modulus,
                public_exponent,
                private_exponent,
                prime1,
                prime2,
                exponent1,
                exponent2,
                coefficient,
            ] => {
                let key = RsaPrivateKeyRef {
                    modulus,
                    public_exponent,
                    private_exponent,
                    prime1,
                    prime2,
                    exponent1,
                    exponent2,
                    coefficient,
                    other_prime_infos: None,
                };
                Private::of_rsa(key).map(Self::Private)
            }
            _ => Err(Fault::Unsupported),
        }
    }

    /// A key of the curve with that name in JSON, of a point and maybe its private number.
    pub fn of_ec_parts(curve: &str, x: &[u8], y: &[u8], d: Option<&[u8]>) -> Result<Self> {
        let curve = Curve::of(curve).ok_or(Fault::Unsupported)?;
        let width = curve.width();
        let mut point = vec![4];
        for number in [x, y] {
            point.extend_from_slice(&padded(number, width)?);
        }
        let public = Public::of_point(&curve, &point)?;
        let Some(d) = d else {
            return Ok(Self::Public(public));
        };
        let d = padded(d, width)?;
        let key = Self::Private(Private::Ec(match curve {
            Curves::P256(()) => Curves::P256(p256::SecretKey::from_slice(&d).map_err(unsupported)?),
            Curves::P384(()) => Curves::P384(p384::SecretKey::from_slice(&d).map_err(unsupported)?),
            Curves::P521(()) => Curves::P521(p521::SecretKey::from_slice(&d).map_err(unsupported)?),
        }));
        // Halves of two keys would sign what nobody can verify.
        if !key.is_pair_of(&Self::Public(public)) {
            return Err(Fault::Unsupported);
        }
        Ok(key)
    }

    /// An Ed25519 key of the bytes of its public or, if there are any, its private half.
    pub fn of_ed25519_parts(x: &[u8], d: Option<&[u8]>) -> Result<Self> {
        d.map_or_else(
            || Public::of_ed25519(x).map(Self::Public),
            |d| Private::of_ed25519(d).map(Self::Private),
        )
    }
}

/// `number` with zeros before it up to `width` bytes.
fn padded(number: &[u8], width: usize) -> Result<Secret> {
    let first = number.iter().position(|byte| *byte != 0);
    let number = &number[first.unwrap_or(number.len())..];
    let before = width.checked_sub(number.len()).ok_or(Fault::Unsupported)?;
    let mut all = vec![0; width];
    all[before..].copy_from_slice(number);
    Ok(Secret::new(all))
}

fn point_parts(key: &EcPublic) -> Vec<Secret> {
    let width = key.width();
    with_curve!(key, key => {
        let point = key.to_sec1_point(false);
        let numbers = point.as_bytes()[1..].chunks(width);
        numbers.map(|number| Secret::new(number.to_vec())).collect()
    })
}

impl Private {
    /// A `PrivateKeyInfo`, or one that is encrypted.
    fn of_pkcs8(bytes: &[u8], password: Option<&[u8]>) -> Result<Self> {
        if EncryptedPrivateKeyInfoRef::from_der_partial(bytes).is_ok() {
            return Self::of_encrypted(bytes, password);
        }
        let (info, _) = PrivateKeyInfoRef::from_der_partial(bytes).map_err(unsupported)?;
        let key = info.private_key.as_bytes();
        match info.algorithm.oid {
            RSA => Self::of_pkcs1(key),
            EC => Self::of_sec1(key, Some(curve_of(info.algorithm.parameters)?)),
            ED25519 => {
                let key = <&OctetStringRef>::from_der(key).map_err(unsupported)?;
                Self::of_ed25519(key.as_bytes())
            }
            _ => Err(Fault::Unsupported),
        }
    }

    fn of_encrypted(bytes: &[u8], password: Option<&[u8]>) -> Result<Self> {
        let (info, _) = EncryptedPrivateKeyInfoRef::from_der_partial(bytes).map_err(unsupported)?;
        let password = usable(password)?;
        let encrypted = info.encrypted_data.as_bytes();
        let plain = info.encryption_algorithm.decrypt(password, encrypted);
        let plain = plain.map_err(|error| match error {
            pkcs8::pkcs5::Error::DecryptFailed => Fault::WrongPassword,
            _ => Fault::Unsupported,
        })?;
        // By chance a wrong password can give a padding that is right, but no key.
        Self::of_pkcs8(&Secret::new(plain), None).map_err(|_| Fault::WrongPassword)
    }

    /// Any form, by what is in it.
    fn of_any(bytes: &[u8], password: Option<&[u8]>) -> Result<Self> {
        Self::of_pkcs1(bytes)
            .or_else(|_| Self::of_sec1(bytes, None))
            .or_else(|_| Self::of_pkcs8(bytes, password))
    }

    fn of_pkcs1(bytes: &[u8]) -> Result<Self> {
        let (key, _) = RsaPrivateKeyRef::from_der_partial(bytes).map_err(unsupported)?;
        Self::of_rsa(key)
    }

    fn of_rsa(key: RsaPrivateKeyRef<'_>) -> Result<Self> {
        if !RSA_SIZES.contains(&(key.modulus.as_bytes().len() * 8)) {
            return Err(Fault::Unsupported);
        }
        let key = rsa::PrivateKey::try_from(key).map_err(unsupported)?;
        Ok(Self::Rsa(Box::new(key)))
    }

    /// An `ECPrivateKey`, which has to name its curve unless it is known.
    fn of_sec1(bytes: &[u8], curve: Option<Curve>) -> Result<Self> {
        let (info, _) = EcPrivateKey::from_der_partial(bytes).map_err(unsupported)?;
        let named = info.parameters.and_then(EcParameters::named_curve);
        let curve = curve.or_else(|| Curve::of_id(named?));
        Ok(Self::Ec(match curve.ok_or(Fault::Unsupported)? {
            Curves::P256(()) => Curves::P256(info.try_into().map_err(unsupported)?),
            Curves::P384(()) => Curves::P384(info.try_into().map_err(unsupported)?),
            Curves::P521(()) => Curves::P521(info.try_into().map_err(unsupported)?),
        }))
    }

    fn of_ed25519(bytes: &[u8]) -> Result<Self> {
        let key = SigningKey::try_from(bytes).map_err(unsupported)?;
        Ok(Self::Ed25519(Box::new(key)))
    }

    fn public(&self) -> Public {
        match self {
            Self::Rsa(key) => Public::Rsa(Box::new(key.to_public_key())),
            Self::Ec(key) => Public::Ec(map_curve!(key, key => key.public_key())),
            Self::Ed25519(key) => Public::Ed25519(Box::new(key.verifying_key())),
        }
    }

    fn to_pkcs8(&self) -> Result<Secret> {
        let bytes = match self {
            Self::Rsa(key) => key.to_pkcs8_der(),
            Self::Ec(key) => with_curve!(key, key => key.to_pkcs8_der()),
            // The crate would write the public half too, which OpenSSL does not.
            Self::Ed25519(key) => {
                let bytes = OctetStringRef::new(key.as_bytes()).and_then(|key| key.to_der());
                let bytes = Secret::new(bytes.map_err(unsupported)?);
                let algorithm = pkcs8::AlgorithmIdentifierRef {
                    oid: ED25519,
                    parameters: None,
                };
                let info = OctetStringRef::new(&bytes)
                    .map(|bytes| PrivateKeyInfoRef::new(algorithm, bytes));
                info.map_err(unsupported)?.try_into()
            }
        };
        let bytes = bytes.map_err(unsupported)?;
        Ok(Secret::new(bytes.as_bytes().to_vec()))
    }
}

/// The password, if it can be one.
fn usable(password: Option<&[u8]>) -> Result<&[u8]> {
    let password = password.ok_or(Fault::NoPassword)?;
    if password.len() > LONGEST_PASSWORD {
        return Err(Fault::LongPassword);
    }
    Ok(password)
}

fn curve_of(parameters: Option<AnyRef<'_>>) -> Result<Curve> {
    let id = parameters.and_then(|any| any.decode_as::<ObjectIdentifier>().ok());
    id.and_then(Curve::of_id).ok_or(Fault::Unsupported)
}

impl Lock<'_> {
    /// A `PrivateKeyInfo` as an encrypted one, as OpenSSL does it: PBES2 with 2048 rounds of
    /// PBKDF2 with SHA-256.
    fn encrypt(&self, bytes: &[u8], random: &mut impl TryCryptoRng) -> Result<Secret> {
        let [mut salt, mut iv] = [[0; 16]; 2];
        let encryption = match self.cipher.to_ascii_lowercase().as_str() {
            "aes-128-cbc" | "aes128" => {
                fill(random, &mut iv)?;
                pbes2::EncryptionScheme::Aes128Cbc { iv }
            }
            "aes-192-cbc" | "aes192" => {
                fill(random, &mut iv)?;
                pbes2::EncryptionScheme::Aes192Cbc { iv }
            }
            "aes-256-cbc" | "aes256" => {
                fill(random, &mut iv)?;
                pbes2::EncryptionScheme::Aes256Cbc { iv }
            }
            _ => return Err(Fault::NoCipher),
        };
        fill(random, &mut salt)?;
        let kdf = pbes2::Pbkdf2Params::hmac_sha256(2048, &salt).map_err(unsupported)?;
        let encryption_algorithm = pkcs8::pkcs5::EncryptionScheme::from(pbes2::Parameters {
            kdf: kdf.into(),
            encryption,
        });
        let encrypted = encryption_algorithm.encrypt(usable(Some(self.password))?, bytes);
        let encrypted = encrypted.map_err(unsupported)?;
        let info = EncryptedPrivateKeyInfoRef {
            encryption_algorithm,
            encrypted_data: OctetStringRef::new(&encrypted).map_err(unsupported)?,
        };
        info.to_der().map(Secret::new).map_err(unsupported)
    }
}

fn fill(random: &mut impl TryCryptoRng, bytes: &mut [u8]) -> Result<()> {
    random.try_fill_bytes(bytes).map_err(|_| Fault::NoRandom)
}

impl Public {
    fn of_spki(bytes: &[u8]) -> Result<Self> {
        let (info, _) = SubjectPublicKeyInfoRef::from_der_partial(bytes).map_err(unsupported)?;
        let key = info.subject_public_key.as_bytes();
        let key = key.ok_or(Fault::Unsupported)?;
        match info.algorithm.oid {
            RSA => Self::of_pkcs1(key),
            EC => Self::of_point(&curve_of(info.algorithm.parameters)?, key),
            ED25519 => Self::of_ed25519(key),
            _ => Err(Fault::Unsupported),
        }
    }

    /// That of an X.509 certificate, of which nothing else is looked at.
    fn of_certificate(bytes: &[u8]) -> Result<Self> {
        let (certificate, _) = Certificate::from_der_partial(bytes).map_err(unsupported)?;
        let key = certificate.tbs_certificate().subject_public_key_info();
        Self::of_spki(&key.to_der().map_err(unsupported)?)
    }

    fn of_pkcs1(bytes: &[u8]) -> Result<Self> {
        let (key, _) = RsaPublicKeyRef::from_der_partial(bytes).map_err(unsupported)?;
        Self::of_rsa(&key)
    }

    fn of_rsa(key: &RsaPublicKeyRef<'_>) -> Result<Self> {
        let [modulus, exponent] = [&key.modulus, &key.public_exponent].map(|number| {
            let bytes = number.as_bytes();
            let bits = u32::try_from(bytes.len() * 8).map_err(unsupported)?;
            rsa::BoxedUint::from_be_slice(bytes, bits).map_err(unsupported)
        });
        let key = rsa::PublicKey::new_with_size_limits(modulus?, exponent?, RSA_SIZES);
        key.map(|key| Self::Rsa(Box::new(key))).map_err(unsupported)
    }

    fn of_point(curve: &Curve, point: &[u8]) -> Result<Self> {
        Ok(Self::Ec(match curve {
            Curves::P256(()) => {
                Curves::P256(p256::PublicKey::from_sec1_bytes(point).map_err(unsupported)?)
            }
            Curves::P384(()) => {
                Curves::P384(p384::PublicKey::from_sec1_bytes(point).map_err(unsupported)?)
            }
            Curves::P521(()) => {
                Curves::P521(p521::PublicKey::from_sec1_bytes(point).map_err(unsupported)?)
            }
        }))
    }

    fn of_ed25519(bytes: &[u8]) -> Result<Self> {
        let key = ed25519_dalek::VerifyingKey::try_from(bytes).map_err(unsupported)?;
        Ok(Self::Ed25519(Box::new(key)))
    }

    fn copy(&self) -> Self {
        match self {
            Self::Rsa(key) => Self::Rsa(key.clone()),
            Self::Ec(key) => Self::Ec(map_curve!(key, key => *key)),
            Self::Ed25519(key) => Self::Ed25519(key.clone()),
        }
    }

    fn to_spki(&self) -> Result<Vec<u8>> {
        let bytes = match self {
            Self::Rsa(key) => key.to_public_key_der(),
            Self::Ec(key) => with_curve!(key, key => key.to_public_key_der()),
            Self::Ed25519(key) => key.to_public_key_der(),
        };
        Ok(bytes.map_err(unsupported)?.into_vec())
    }

    fn about(&self) -> About {
        let (kind, curve) = match self {
            Self::Rsa(_) => ("rsa", None),
            Self::Ec(key) => ("ec", Some(key.name())),
            Self::Ed25519(_) => ("ed25519", None),
        };
        let (bits, exponent) = match self {
            Self::Rsa(key) => (key.n().bit_width(), key.e_bytes().into_vec()),
            _ => (0, Vec::new()),
        };
        About {
            kind,
            curve,
            bits,
            exponent,
        }
    }
}

/// A key to be made.
pub enum New {
    Rsa { bits: usize, exponent: u32 },
    Curve(Curve),
    Ed25519,
}

impl New {
    /// By the name of the kind, and what is said about it.
    pub fn of(kind: &str, curve: &str, bits: usize, exponent: u32) -> Option<Self> {
        match kind {
            "rsa" => Some(Self::Rsa { bits, exponent }),
            "ec" => Curve::of(curve).map(Self::Curve),
            "ed25519" => Some(Self::Ed25519),
            _ => None,
        }
    }

    /// It takes seconds for large ones of RSA.
    pub fn make(self, random: &mut impl TryCryptoRng) -> Result<Key> {
        let no_random = |_| Fault::NoRandom;
        Ok(Key::Private(match self {
            Self::Rsa { bits, exponent } => {
                if bits < rsa::PublicKey::MIN_SIZE {
                    return Err(Fault::SmallModulus);
                }
                if bits > *RSA_SIZES.end() {
                    return Err(Fault::LargeModulus);
                }
                // With an even one there is none, and the search would not end.
                if exponent < 3 || exponent % 2 == 0 {
                    return Err(Fault::OtherExponent);
                }
                let key = rsa::PrivateKey::new_with_exp(random, bits, exponent.into());
                Private::Rsa(Box::new(key.map_err(|error| match error {
                    rsa::Error::Rng => Fault::NoRandom,
                    _ => Fault::Unsupported,
                })?))
            }
            Self::Curve(curve) => Private::Ec(match curve {
                Curves::P256(()) => {
                    Curves::P256(Generate::try_generate_from_rng(random).map_err(no_random)?)
                }
                Curves::P384(()) => {
                    Curves::P384(Generate::try_generate_from_rng(random).map_err(no_random)?)
                }
                Curves::P521(()) => {
                    Curves::P521(Generate::try_generate_from_rng(random).map_err(no_random)?)
                }
            }),
            Self::Ed25519 => {
                let mut bytes = WipeOnDrop::new([0; 32]);
                random.try_fill_bytes(&mut *bytes).map_err(no_random)?;
                Private::Ed25519(Box::new(SigningKey::from_bytes(&bytes)))
            }
        }))
    }
}

/// Random bytes of the system for the crates.
pub struct Random<F>(pub F);

impl<F: FnMut(&mut [u8]) -> io::Result<()>> rsa::rand_core::TryRng for Random<F> {
    type Error = io::Error;

    fn try_next_u32(&mut self) -> io::Result<u32> {
        let mut bytes = [0; 4];
        (self.0)(&mut bytes)?;
        Ok(u32::from_ne_bytes(bytes))
    }

    fn try_next_u64(&mut self) -> io::Result<u64> {
        let mut bytes = [0; 8];
        (self.0)(&mut bytes)?;
        Ok(u64::from_ne_bytes(bytes))
    }

    fn try_fill_bytes(&mut self, bytes: &mut [u8]) -> io::Result<()> {
        (self.0)(bytes)
    }
}

impl<F: FnMut(&mut [u8]) -> io::Result<()>> TryCryptoRng for Random<F> {}

#[cfg(test)]
mod tests;
