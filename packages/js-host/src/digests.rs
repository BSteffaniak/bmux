//! Hashes, and keys made of passwords and secrets, by the crates of `RustCrypto`. Nothing here
//! computes one itself.

use std::io;

use blake2::{Blake2b512, Blake2s256};
use digest::{Digest as _, DynDigest, ExtendableOutput, Update as _, XofReader};
use hkdf::SimpleHkdf;
use hmac::{Hmac, KeyInit as _, SimpleHmac};
use md5::Md5;
use sha1::Sha1;
use sha2::{Sha224, Sha256, Sha384, Sha512, Sha512_224, Sha512_256};
use sha3::{Sha3_224, Sha3_256, Sha3_384, Sha3_512};
use shake::{Shake128, Shake256};

/// The names in the order of `crypto.getHashes()`.
pub const NAMES: &[&str] = &[
    "RSA-MD5",
    "RSA-SHA1",
    "RSA-SHA1-2",
    "RSA-SHA224",
    "RSA-SHA256",
    "RSA-SHA3-224",
    "RSA-SHA3-256",
    "RSA-SHA3-384",
    "RSA-SHA3-512",
    "RSA-SHA384",
    "RSA-SHA512",
    "RSA-SHA512/224",
    "RSA-SHA512/256",
    "blake2b512",
    "blake2s256",
    "id-rsassa-pkcs1-v1_5-with-sha3-224",
    "id-rsassa-pkcs1-v1_5-with-sha3-256",
    "id-rsassa-pkcs1-v1_5-with-sha3-384",
    "id-rsassa-pkcs1-v1_5-with-sha3-512",
    "md5",
    "md5WithRSAEncryption",
    "sha1",
    "sha1WithRSAEncryption",
    "sha224",
    "sha224WithRSAEncryption",
    "sha256",
    "sha256WithRSAEncryption",
    "sha3-224",
    "sha3-256",
    "sha3-384",
    "sha3-512",
    "sha384",
    "sha384WithRSAEncryption",
    "sha512",
    "sha512-224",
    "sha512-224WithRSAEncryption",
    "sha512-256",
    "sha512-256WithRSAEncryption",
    "sha512WithRSAEncryption",
    "shake128",
    "shake256",
    "ssl3-md5",
    "ssl3-sha1",
];

/// A hash function.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Hash {
    Blake2b512,
    Blake2s256,
    Md5,
    Sha1,
    Sha224,
    Sha256,
    Sha384,
    Sha512,
    Sha512Of224,
    Sha512Of256,
    Sha3Of224,
    Sha3Of256,
    Sha3Of384,
    Sha3Of512,
    Shake128,
    Shake256,
}

/// `$body` with `$D` as the type of `$hash`, or `$other` for those with output of any length.
macro_rules! with_type {
    ($hash:expr, $D:ident => $body:expr, $other:expr) => {
        with_type!(@ $hash, $D, $body, $other;
            Blake2b512 = Blake2b512, Blake2s256 = Blake2s256, Md5 = Md5, Sha1 = Sha1,
            Sha224 = Sha224, Sha256 = Sha256, Sha384 = Sha384, Sha512 = Sha512,
            Sha512Of224 = Sha512_224, Sha512Of256 = Sha512_256, Sha3Of224 = Sha3_224,
            Sha3Of256 = Sha3_256, Sha3Of384 = Sha3_384, Sha3Of512 = Sha3_512)
    };
    (@ $hash:expr, $D:ident, $body:expr, $other:expr; $($name:ident = $type:ty),*) => {
        match $hash {
            $(Self::$name => {
                type $D = $type;
                $body
            })*
            _ => $other,
        }
    };
}

/// The same for those of which HMAC can keep what it has after the key, so that each round of
/// PBKDF2 starts from there.
macro_rules! with_quick_type {
    ($hash:expr, $D:ident => $body:expr, $other:expr) => {
        with_type!(@ $hash, $D, $body, $other;
            Md5 = Md5, Sha1 = Sha1, Sha224 = Sha224, Sha256 = Sha256, Sha384 = Sha384,
            Sha512 = Sha512, Sha512Of224 = Sha512_224, Sha512Of256 = Sha512_256)
    };
}

impl Hash {
    /// The one of that name, as OpenSSL finds it: in any case and with its other names.
    pub fn of(name: &str) -> Option<Self> {
        let whole = name.to_ascii_lowercase();
        let name = whole
            .strip_prefix("rsa-")
            .or_else(|| whole.strip_prefix("id-rsassa-pkcs1-v1_5-with-"))
            .or_else(|| whole.strip_suffix("withrsaencryption"))
            .or_else(|| {
                whole
                    .strip_prefix("ssl3-")
                    .filter(|n| matches!(*n, "md5" | "sha1"))
            })
            .unwrap_or(&whole);
        Some(match name {
            "blake2b512" | "blake2b-512" => Self::Blake2b512,
            "blake2s256" | "blake2s-256" => Self::Blake2s256,
            "md5" => Self::Md5,
            "sha1" | "sha-1" | "sha1-2" => Self::Sha1,
            "sha224" | "sha-224" | "sha2-224" => Self::Sha224,
            "sha256" | "sha-256" | "sha2-256" => Self::Sha256,
            "sha384" | "sha-384" | "sha2-384" => Self::Sha384,
            "sha512" | "sha-512" | "sha2-512" => Self::Sha512,
            "sha512-224" | "sha-512/224" | "sha2-512/224" => Self::Sha512Of224,
            "sha512-256" | "sha-512/256" | "sha2-512/256" => Self::Sha512Of256,
            // Not without what stands before.
            "sha512/224" if name != whole => Self::Sha512Of224,
            "sha512/256" if name != whole => Self::Sha512Of256,
            "sha3-224" => Self::Sha3Of224,
            "sha3-256" => Self::Sha3Of256,
            "sha3-384" => Self::Sha3Of384,
            "sha3-512" => Self::Sha3Of512,
            "shake128" | "shake-128" => Self::Shake128,
            "shake256" | "shake-256" => Self::Shake256,
            _ => return None,
        })
    }

    /// How many bytes it gives; those with any number give as many when nobody says one.
    pub fn size(self) -> usize {
        with_type!(self, D => <D as digest::Digest>::output_size(), match self {
            Self::Shake128 => 16,
            _ => 32,
        })
    }

    pub const fn has_any_size(self) -> bool {
        matches!(self, Self::Shake128 | Self::Shake256)
    }

    /// One that hashes what it is given.
    pub fn start(self) -> Running {
        Running(
            with_type!(self, D => State::Plain(Box::new(D::new())), match self {
                Self::Shake128 => State::Shake128(Shake128::default()),
                _ => State::Shake256(Shake256::default()),
            }),
        )
    }

    /// HMAC with it and `key`. `None` when there is none.
    pub fn keyed(self, key: &[u8]) -> Option<Running> {
        with_type!(self, D => {
            let mac = SimpleHmac::<D>::new_from_slice(key).ok()?;
            Some(Running(State::Keyed(Box::new(mac))))
        }, None)
    }

    /// PBKDF2 with HMAC.
    pub fn pbkdf2(
        self,
        password: &[u8],
        salt: &[u8],
        rounds: u32,
        size: usize,
    ) -> io::Result<Vec<u8>> {
        let mut key = room(size)?;
        let made = with_quick_type!(self, D => {
            pbkdf2::pbkdf2::<Hmac<D>>(password, salt, rounds, &mut key)
        }, with_type!(self, D => {
            pbkdf2::pbkdf2::<SimpleHmac<D>>(password, salt, rounds, &mut key)
        }, return Err(io::ErrorKind::Unsupported.into())));
        made.map_err(io::Error::other)?;
        Ok(key)
    }

    /// HKDF with HMAC, for at most 255 times its size.
    pub fn hkdf(self, key: &[u8], salt: &[u8], info: &[u8], size: usize) -> io::Result<Vec<u8>> {
        let mut made = room(size)?;
        with_type!(self, D => {
            let hkdf = SimpleHkdf::<D>::new(Some(salt), key);
            // Longer than it can be.
            hkdf.expand(info, &mut made).map_err(|_| io::ErrorKind::InvalidInput)?;
            Ok(made)
        }, Err(io::ErrorKind::Unsupported.into()))
    }
}

/// `size` zeros, if there is memory for them.
fn room(size: usize) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    bytes.try_reserve_exact(size)?;
    bytes.resize(size, 0);
    Ok(bytes)
}

/// The cost of scrypt.
#[derive(Clone, Copy, Debug)]
pub struct ScryptCost {
    /// N, a power of two.
    pub cost: u64,
    /// r
    pub block_size: u32,
    /// p
    pub parallel: u32,
}

impl ScryptCost {
    fn params(self) -> Option<scrypt::Params> {
        if !self.cost.is_power_of_two() || self.cost < 2 {
            return None;
        }
        let log = u8::try_from(self.cost.trailing_zeros()).ok()?;
        scrypt::Params::new(log, self.block_size, self.parallel).ok()
    }

    pub fn is_valid(self) -> bool {
        self.params().is_some()
    }

    /// How many bytes it takes, as OpenSSL counts them.
    pub fn memory(self) -> u128 {
        let block = 128 * u128::from(self.block_size);
        block * u128::from(self.parallel) + block * (u128::from(self.cost) + 2)
    }

    pub fn derive(self, password: &[u8], salt: &[u8], size: usize) -> io::Result<Vec<u8>> {
        let invalid = || io::Error::from(io::ErrorKind::InvalidInput);
        let params = self.params().ok_or_else(invalid)?;
        let mut key = room(size)?;
        if size == 0 {
            return Ok(key);
        }
        // The crate ends the program when there is no memory, so that is asked first.
        let memory = usize::try_from(self.memory()).map_err(|_| io::ErrorKind::OutOfMemory)?;
        Vec::<u8>::new().try_reserve_exact(memory)?;
        scrypt::scrypt(password, salt, &params, &mut key).map_err(|_| invalid())?;
        Ok(key)
    }
}

/// HMAC with any hash.
trait Keyed {
    fn update(&mut self, bytes: &[u8]);
    fn finish(self: Box<Self>) -> Vec<u8>;
}

impl<M: digest::Mac> Keyed for M {
    fn update(&mut self, bytes: &[u8]) {
        digest::Mac::update(self, bytes);
    }

    fn finish(self: Box<Self>) -> Vec<u8> {
        self.finalize().into_bytes().to_vec()
    }
}

enum State {
    Plain(Box<dyn DynDigest>),
    Shake128(Shake128),
    Shake256(Shake256),
    Keyed(Box<dyn Keyed>),
}

/// A hash under way.
pub struct Running(State);

impl Running {
    pub fn update(&mut self, bytes: &[u8]) {
        match &mut self.0 {
            State::Plain(hash) => hash.update(bytes),
            State::Shake128(hash) => hash.update(bytes),
            State::Shake256(hash) => hash.update(bytes),
            State::Keyed(hash) => hash.update(bytes),
        }
    }

    /// Another that goes on from here. HMAC has none.
    pub fn copy(&self) -> Option<Self> {
        Some(Self(match &self.0 {
            State::Plain(hash) => State::Plain(hash.box_clone()),
            State::Shake128(hash) => State::Shake128(hash.clone()),
            State::Shake256(hash) => State::Shake256(hash.clone()),
            State::Keyed(_) => return None,
        }))
    }

    /// The hash; `size` is for those that have any.
    pub fn finish(self, size: usize) -> io::Result<Vec<u8>> {
        let read = |mut from: Box<dyn XofReader>| {
            let mut bytes = room(size)?;
            from.read(&mut bytes);
            Ok(bytes)
        };
        match self.0 {
            State::Plain(hash) => Ok(hash.finalize().into_vec()),
            State::Shake128(hash) => read(Box::new(hash.finalize_xof())),
            State::Shake256(hash) => read(Box::new(hash.finalize_xof())),
            State::Keyed(hash) => Ok(hash.finish()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(bytes: &[u8]) -> String {
        use std::fmt::Write as _;
        bytes.iter().fold(String::new(), |mut text, byte| {
            let _ = write!(text, "{byte:02x}");
            text
        })
    }

    fn hashed(name: &str, text: &[u8]) -> String {
        let hash = Hash::of(name).unwrap();
        let mut running = hash.start();
        // In two parts, of which the first is copied.
        let (first, second) = text.split_at(text.len() / 2);
        running.update(first);
        let mut running = running.copy().unwrap();
        running.update(second);
        hex(&running.finish(hash.size()).unwrap())
    }

    /// The examples of FIPS 180-4 and 202 (NIST), RFC 1321 and RFC 7693.
    #[test]
    fn hashes_are_those_of_their_standards() {
        let two_blocks = b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq";
        for (name, text, expected) in [
            ("md5", &b"abc"[..], "900150983cd24fb0d6963f7d28e17f72"),
            ("md5", b"", "d41d8cd98f00b204e9800998ecf8427e"),
            ("sha1", b"abc", "a9993e364706816aba3e25717850c26c9cd0d89d"),
            (
                "sha1",
                two_blocks,
                "84983e441c3bd26ebaae4aa1f95129e5e54670f1",
            ),
            (
                "sha224",
                b"abc",
                "23097d223405d8228642a477bda255b32aadbce4bda0b3f7e36c9da7",
            ),
            (
                "sha256",
                b"abc",
                "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad",
            ),
            (
                "sha256",
                two_blocks,
                "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1",
            ),
            (
                "sha384",
                b"abc",
                "cb00753f45a35e8bb5a03d699ac65007272c32ab0eded1631a8b605a43ff5bed8086072ba1e7cc2358baeca134c825a7",
            ),
            (
                "sha512",
                b"abc",
                "ddaf35a193617abacc417349ae20413112e6fa4e89a97ea20a9eeee64b55d39a2192992a274fc1a836ba3c23a3feebbd454d4423643ce80e2a9ac94fa54ca49f",
            ),
            (
                "sha512-224",
                b"abc",
                "4634270f707b6a54daae7530460842e20e37ed265ceee9a43e8924aa",
            ),
            (
                "sha512-256",
                b"abc",
                "53048e2681941ef99b2e29b76b4c7dabe4c2d0c634fc6d46e0e2f13107e7af23",
            ),
            (
                "sha3-224",
                b"abc",
                "e642824c3f8cf24ad09234ee7d3c766fc9a3a5168d0c94ad73b46fdf",
            ),
            (
                "sha3-256",
                b"abc",
                "3a985da74fe225b2045c172d6bd390bd855f086e3e9d525b46bfe24511431532",
            ),
            (
                "sha3-384",
                b"abc",
                "ec01498288516fc926459f58e2c6ad8df9b473cb0fc08c2596da7cf0e49be4b298d88cea927ac7f539f1edf228376d25",
            ),
            (
                "sha3-512",
                b"abc",
                "b751850b1a57168a5693cd924b6b096e08f621827444f70d884f5d0240d2712e10e116e9192af3c91a7ec57647e3934057340b4cf408d5a56592f8274eec53f0",
            ),
            ("shake128", b"", "7f9c2ba4e88f827d616045507605853e"),
            (
                "shake256",
                b"",
                "46b9dd2b0ba88d13233b3feb743eeb243fcd52ea62b81b82b50c27646ed5762f",
            ),
            (
                "blake2b512",
                b"abc",
                "ba80a53f981c4d0d6a2797b69f12f6e94c212f14685ac4b74b12bb6fdbffa2d17d87c5392aab792dc252d5de4533cc9518d38aa8dbf1925ab92386edd4009923",
            ),
            (
                "blake2s256",
                b"abc",
                "508c5e8c327c14e2e1a72ba34eeb452f37458b209ed63a294d999b4c86675982",
            ),
        ] {
            assert_eq!(hashed(name, text), expected, "{name}");
        }
    }

    #[test]
    fn every_listed_name_is_known() {
        assert!(NAMES.is_sorted_by_key(|name| name.as_bytes()));
        for name in NAMES {
            assert!(Hash::of(name).is_some(), "{name}");
        }
        for name in ["", "nope", "rsa-", "md4", "ssl3-sha256", "sha512/256"] {
            assert!(Hash::of(name).is_none(), "{name}");
        }
    }

    /// RFC 2202 and RFC 4231.
    #[test]
    fn hmac_is_that_of_its_standard() {
        let long = [0xaa; 131];
        let question = &b"what do ya want for nothing?"[..];
        for (name, key, text, expected) in [
            (
                "md5",
                &b"Jefe"[..],
                question,
                "750c783e6ab0b503eaa86e310a5db738",
            ),
            (
                "sha1",
                b"Jefe",
                question,
                "effcdf6ae5eb2fa2d27416d5f184df9c259a7c79",
            ),
            (
                "sha256",
                b"Jefe",
                question,
                "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843",
            ),
            (
                "sha512",
                b"Jefe",
                question,
                "164b7a7bfcf819e2e395fbe73b56e0a387bd64222e831fd610270cd7ea2505549758bf75c05a994a6d034f65f8f0e6fdcaeab1a34d4a6b4b636e070a38bce737",
            ),
            (
                "sha256",
                &long,
                b"Test Using Larger Than Block-Size Key - Hash Key First",
                "60e431591ee0b67f0d8a26aacbf5b77f8e0bc6213728c5140546040f0ee37f54",
            ),
        ] {
            let mut running = Hash::of(name).unwrap().keyed(key).unwrap();
            running.update(text);
            assert!(running.copy().is_none());
            assert_eq!(hex(&running.finish(0).unwrap()), expected, "{name}");
        }
        assert!(Hash::Shake128.keyed(b"key").is_none());
    }

    /// RFC 6070 and RFC 7914.
    #[test]
    fn pbkdf2_is_that_of_its_standard() {
        for (hash, password, salt, rounds, expected) in [
            (
                Hash::Sha1,
                &b"password"[..],
                &b"salt"[..],
                1,
                "0c60c80f961f0e71f3a9b524af6012062fe037a6",
            ),
            (
                Hash::Sha1,
                b"password",
                b"salt",
                2,
                "ea6c014dc72d6f8ccd1ed92ace1d41f0d8de8957",
            ),
            (
                Hash::Sha1,
                b"password",
                b"salt",
                4096,
                "4b007901b765489abead49d926f721d065a429c1",
            ),
            (
                Hash::Sha1,
                b"passwordPASSWORDpassword",
                b"saltSALTsaltSALTsaltSALTsaltSALTsalt",
                4096,
                "3d2eec4fe41c849b80c8d83662c0e44a8b291a964cf2f07038",
            ),
            (
                Hash::Sha1,
                b"pass\0word",
                b"sa\0lt",
                4096,
                "56fa6aa75548099dcc37d7f03425e0c3",
            ),
            (
                Hash::Sha256,
                b"passwd",
                b"salt",
                1,
                "55ac046e56e3089fec1691c22544b605f94185216dde0465e68b9d57c20dacbc49ca9cccf179b645991664b39d77ef317c71b845b1e30bd509112041d3a19783",
            ),
        ] {
            let key = hash.pbkdf2(password, salt, rounds, expected.len() / 2);
            assert_eq!(hex(&key.unwrap()), expected);
        }
    }

    /// RFC 5869.
    #[test]
    fn hkdf_is_that_of_its_standard() {
        let salt: Vec<u8> = (0..=0x0c).collect();
        let info: Vec<u8> = (0xf0..=0xf9).collect();
        for (salt, info, expected) in [
            (
                &salt[..],
                &info[..],
                "3cb25f25faacd57a90434f64d0362f2a2d2d0a90cf1a5a4c5db02d56ecc4c5bf34007208d5b887185865",
            ),
            (
                &[],
                &[],
                "8da4e775a563c18f715f802a063c5a31b8a11f5c5ee1879ec3454e5f3c738d2d9d201395faa4b61a96c8",
            ),
        ] {
            let made = Hash::Sha256.hkdf(&[0x0b; 22], salt, info, 42).unwrap();
            assert_eq!(hex(&made), expected);
        }
        assert!(Hash::Sha256.hkdf(b"key", b"", b"", 255 * 32 + 1).is_err());
    }

    /// RFC 7914.
    #[test]
    fn scrypt_is_that_of_its_standard() {
        for (password, salt, (cost, block_size, parallel), expected) in [
            (
                &b""[..],
                &b""[..],
                (16, 1, 1),
                "77d6576238657b203b19ca42c18a0497f16b4844e3074ae8dfdffa3fede21442fcd0069ded0948f8326a753a0fc81f17e8d3e0fb2e0d3628cf35e20c38d18906",
            ),
            (
                b"password",
                b"NaCl",
                (1024, 8, 16),
                "fdbabe1c9d3472007856e7190d01e9fe7c6ad7cbc8237830e77376634b3731622eaf30d92e22a3886ff109279d9830dac727afb94a83ee6d8360cbdfa2cc0640",
            ),
            (
                b"pleaseletmein",
                b"SodiumChloride",
                (16384, 8, 1),
                "7023bdcb3afd7348461c06cd81fd38ebfda8fbba904f8e3ea9b543f6545da1f2d5432955613f0fcf62d49705242a9af9e61e85dc0d651e40dfcf017b45575887",
            ),
        ] {
            let cost = ScryptCost {
                cost,
                block_size,
                parallel,
            };
            assert_eq!(hex(&cost.derive(password, salt, 64).unwrap()), expected);
        }
        for cost in [0, 1, 1000, 1 << 63] {
            let cost = ScryptCost {
                cost,
                block_size: 8,
                parallel: 1,
            };
            assert!(cost.derive(b"", b"", 64).is_err());
        }
    }
}
