//! The vectors of the standards, and GCM compared with the crate `aes-gcm`.

use aes_gcm::aead::{AeadInOut, KeyInit, Nonce};
use aes_gcm::{AesGcm, aes};
use cbc::cipher::typenum::{U1, U8, U12, U16, U128};

use super::{BLOCK, Ciphering, Engine, Kind, MOST_TEXT, Wrong};

const GCM: [(usize, &str, &str, &str); 9] = [
    (
        16,
        "cafebabefacedbaddecaf888",
        "42831ec2217774244b7221b784d0d49ce3aa212f2c02a4e035c17e2329aca12e21d514b25466931c7d8f6a5aac84aa051ba30b396a0aac973d58e091",
        "5bc94fbc3221a5db94fae95ae7121a47",
    ),
    (
        16,
        "cafebabefacedbad",
        "61353b4c2806934a777ff51fa22a4755699b2a714fcdc6f83766e5f97b6c742373806900e49f24b22b097544d4896b424989b5e1ebac0f07c23f4598",
        "3612d2e79e3b0785561be14aaca2fccb",
    ),
    (
        16,
        "9313225df88406e555909c5aff5269aa6a7a9538534f7da1e4c303d2a318a728c3c0c95156809539fcf0e2429a6b525416aedbf5a0de6a57a637b39b",
        "8ce24998625615b603a033aca13fb894be9112a5c3a211a8ba262a3cca7e2ca701e4a9a4fba43c90ccdcb281d48c7c6fd62875d2aca417034c34aee5",
        "619cc5aefffe0bfa462af43c1699d050",
    ),
    (
        24,
        "cafebabefacedbaddecaf888",
        "3980ca0b3c00e841eb06fac4872a2757859e1ceaa6efd984628593b40ca1e19c7d773d00c144c525ac619d18c84a3f4718e2448b2fe324d9ccda2710",
        "2519498e80f1478f37ba55bd6d27618c",
    ),
    (
        24,
        "cafebabefacedbad",
        "0f10f599ae14a154ed24b36e25324db8c566632ef2bbb34f8347280fc4507057fddc29df9a471f75c66541d4d4dad1c9e93a19a58e8b473fa0f062f7",
        "65dcc57fcf623a24094fcca40d3533f8",
    ),
    (
        24,
        "9313225df88406e555909c5aff5269aa6a7a9538534f7da1e4c303d2a318a728c3c0c95156809539fcf0e2429a6b525416aedbf5a0de6a57a637b39b",
        "d27e88681ce3243c4830165a8fdcf9ff1de9a1d8e6b447ef6ef7b79828666e4581e79012af34ddd9e2f037589b292db3e67c036745fa22e7e9b7373b",
        "dcf566ff291c25bbb8568fc3d376a6d9",
    ),
    (
        32,
        "cafebabefacedbaddecaf888",
        "522dc1f099567d07f47f37a32a84427d643a8cdcbfe5c0c97598a2bd2555d1aa8cb08e48590dbb3da7b08b1056828838c5f61e6393ba7a0abcc9f662",
        "76fc6ece0f4e1768cddf8853bb2d551b",
    ),
    (
        32,
        "cafebabefacedbad",
        "c3762df1ca787d32ae47c13bf19844cbaf1ae14d0b976afac52ff7d79bba9de0feb582d33934a4f0954cc2363bc73f7862ac430e64abe499f47c9b1f",
        "3a337dbf46a792c45e454913fe2ea8f2",
    ),
    (
        32,
        "9313225df88406e555909c5aff5269aa6a7a9538534f7da1e4c303d2a318a728c3c0c95156809539fcf0e2429a6b525416aedbf5a0de6a57a637b39b",
        "5a8def2f0c9e53f1f75d7853659e2a20eeb2b22aafde6419a058ab4f6f746bf40fc0c3b780f244452da3ebf1c5d82cdea2418997200ef82e44ae7e3f",
        "a44a8266ee1c8eb0c8b5d4cf5ae9f19a",
    ),
];
const PLAIN: [(&str, &str, &str); 6] = [
    (
        "aes-128-cbc",
        "2b7e151628aed2a6abf7158809cf4f3c",
        "7649abac8119b246cee98e9b12e9197d5086cb9b507219ee95db113a917678b273bed6b8e3c1743b7116e69e222295163ff1caa1681fac09120eca307586e1a7",
    ),
    (
        "aes-192-cbc",
        "8e73b0f7da0e6452c810f32b809079e562f8ead2522c6b7b",
        "4f021db243bc633d7178183a9fa071e8b4d9ada9ad7dedf4e5e738763f69145a571b242012fb7ae07fa9baac3df102e008b0e27988598881d920a9e64f5615cd",
    ),
    (
        "aes-256-cbc",
        "603deb1015ca71be2b73aef0857d77811f352c073b6108d72d9810a30914dff4",
        "f58c4c04d6e5f1ba779eabfb5f7bfbd69cfc4e967edb808d679f777bc6702c7d39f23369a9d9bacfa530e26304231461b2eb05e2c39be9fcda6c19078c6a9d1b",
    ),
    (
        "aes-128-ctr",
        "2b7e151628aed2a6abf7158809cf4f3c",
        "874d6191b620e3261bef6864990db6ce9806f66b7970fdff8617187bb9fffdff5ae4df3edbd5d35e5b4f09020db03eab1e031dda2fbe03d1792170a0f3009cee",
    ),
    (
        "aes-192-ctr",
        "8e73b0f7da0e6452c810f32b809079e562f8ead2522c6b7b",
        "1abc932417521ca24f2b0459fe7e6e0b090339ec0aa6faefd5ccc2c6f4ce8e941e36b26bd1ebc670d1bd1d665620abf74f78a7f6d29809585a97daec58c6b050",
    ),
    (
        "aes-256-ctr",
        "603deb1015ca71be2b73aef0857d77811f352c073b6108d72d9810a30914dff4",
        "601ec313775789a5b7a7f504bbf3d228f443e3ca4d62b59aca84e990cacaf5c52b0930daa23de94ce87017ba2d84988ddfc9c58db67aada613c2dd08457941a6",
    ),
];

fn unhex(text: &str) -> Vec<u8> {
    let digits: Vec<_> = text.chars().map(|c| c.to_digit(16).unwrap()).collect();
    let pairs = digits.chunks(2);
    pairs
        .map(|pair| u8::try_from(pair[0] * 16 + pair[1]).unwrap())
        .collect()
}

/// Numbers that are always the same, and look random.
struct Numbers(u32);

impl Numbers {
    fn next(&mut self) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 17;
        self.0 ^= self.0 << 5;
        usize::try_from(self.0).unwrap()
    }

    fn below(&mut self, most: usize) -> usize {
        self.next() % most
    }

    fn bytes(&mut self, size: usize) -> Vec<u8> {
        (0..size).map(|_| self.next().to_le_bytes()[1]).collect()
    }

    /// `bytes` in parts, some of them empty.
    fn cut<'a>(&mut self, mut bytes: &'a [u8]) -> Vec<&'a [u8]> {
        let mut parts = Vec::new();
        while !bytes.is_empty() {
            let most = [3, 18, 90][self.below(3)];
            let (part, rest) = bytes.split_at(self.below(most).min(bytes.len()));
            parts.push(part);
            bytes = rest;
        }
        parts
    }
}

/// What comes of `parts` and the tag.
fn run(
    mut cipher: Ciphering,
    parts: &[&[u8]],
    tag: Option<&[u8]>,
) -> Result<(Vec<u8>, Option<[u8; BLOCK]>), Wrong> {
    let mut all = Vec::new();
    for part in parts {
        all.extend_from_slice(&cipher.update(part.to_vec())?);
    }
    let (last, tag) = cipher.finish(tag)?;
    all.extend_from_slice(&last);
    Ok((all, tag))
}

fn start(name: &str, key: &[u8], iv: &[u8], encrypts: bool) -> Ciphering {
    Ciphering::start(Kind::of(name).unwrap(), key, iv, encrypts)
        .ok()
        .unwrap()
}

/// NIST SP 800-38A, F.2 and F.5.
#[test]
fn cbc_and_ctr_are_those_of_the_standard() {
    let text = unhex(
        "6bc1bee22e409f96e93d7e117393172aae2d8a571e03ac9c9eb76fac45af8e5130c81c46a35ce411e5fbc1191a0a52eff69f2445df4f9b17ad2b417be66c3710",
    );
    let mut numbers = Numbers(1);
    for (name, key, expected) in PLAIN {
        let iv = if name.ends_with("cbc") {
            "000102030405060708090a0b0c0d0e0f"
        } else {
            "f0f1f2f3f4f5f6f7f8f9fafbfcfdfeff"
        };
        let (key, iv, expected) = (unhex(key), unhex(iv), unhex(expected));
        for (encrypts, from, to) in [(true, &text, &expected), (false, &expected, &text)] {
            for _ in 0..30 {
                let mut cipher = start(name, &key, &iv, encrypts);
                cipher.pad(false);
                let made = run(cipher, &numbers.cut(from), None).unwrap();
                assert_eq!(made, (to.clone(), None), "{name}");
            }
        }
    }
}

/// The test cases of the GCM specification that NIST took over, with start values of 8, 12 and 60
/// bytes.
#[test]
fn gcm_is_that_of_the_standard() {
    let text = unhex(
        "d9313225f88406e5a55909c5aff5269a86a7a9531534f7da2e4c303d8a318a721c3c0c95956809532fcf0e2449a6b525b16aedf5aa0de657ba637b39",
    );
    let key = unhex("feffe9928665731c6d6a8f9467308308feffe9928665731c6d6a8f9467308308");
    let extra = unhex("feedfacedeadbeeffeedfacedeadbeefabaddad2");
    for (size, iv, expected, tag) in GCM {
        let name = format!("aes-{}-gcm", size * 8);
        let (iv, expected, tag) = (unhex(iv), unhex(expected), unhex(tag));
        let begin = |encrypts| {
            let mut cipher = start(&name, &key[..size], &iv, encrypts);
            cipher.add_extra(&extra).unwrap();
            cipher
        };
        let (made, own) = run(begin(true), &[&text], None).unwrap();
        assert_eq!(
            (&made, own.unwrap().as_slice()),
            (&expected, tag.as_slice())
        );
        let back = run(begin(false), &[&expected], Some(&tag));
        assert_eq!(back, Ok((text.clone(), None)));
    }
}

/// With each length of text, other bytes and parts.
#[test]
fn gcm_in_parts_is_that_of_the_crate() {
    let mut numbers = Numbers(7);
    macro_rules! compare {
        ($($name:literal $Aes:ty, $size:ty;)*) => { $(
            for round in 0..150 {
                let cipher = Kind::of($name).unwrap();
                let (key, text) = (numbers.bytes(cipher.key), numbers.bytes(round));
                let size = numbers.below(70);
                let extra = numbers.bytes(size);
                let iv = numbers.bytes(<$size as cbc::cipher::typenum::Unsigned>::USIZE);
                let crates = AesGcm::<$Aes, $size>::new_from_slice(&key).unwrap();
                let nonce = Nonce::<AesGcm<$Aes, $size>>::try_from(iv.as_slice()).unwrap();
                let mut expected = text.clone();
                let tag = crates.encrypt_inout_detached(&nonce, &extra, expected.as_mut_slice().into()).unwrap();

                let mut begin = |encrypts| {
                    let mut cipher = start($name, &key, &iv, encrypts);
                    for part in numbers.cut(&extra) {
                        cipher.add_extra(part).unwrap();
                    }
                    cipher
                };
                let (there, back, wrong) = (begin(true), begin(false), begin(false));
                let (made, own) = run(there, &numbers.cut(&text), None).unwrap();
                assert_eq!((&made, own.unwrap().as_slice()), (&expected, tag.as_slice()), "{round}");
                let size = [4, 8, 12, 13, 14, 15, 16][numbers.below(7)];
                let made = run(back, &numbers.cut(&expected), Some(&tag[..size]));
                assert_eq!(made, Ok((text, None)));

                // One bit anywhere.
                let (mut tag, mut bytes) = (tag.to_vec(), expected);
                let at = numbers.below(tag.len() + bytes.len());
                let bit = 1 << numbers.below(8);
                match at.checked_sub(tag.len()) {
                    Some(at) => bytes[at] ^= bit,
                    None => tag[at] ^= bit,
                }
                let made = run(wrong, &numbers.cut(&bytes), Some(&tag));
                assert_eq!(made, Err(Wrong::Tag));
            }
        )* };
    }
    compare! {
        "aes-128-gcm" aes::Aes128, U12; "aes-192-gcm" aes::Aes192, U12; "aes-256-gcm" aes::Aes256, U12;
        "aes-128-gcm" aes::Aes128, U1; "aes-192-gcm" aes::Aes192, U8; "aes-256-gcm" aes::Aes256, U16;
        "aes-256-gcm" aes::Aes256, U128;
    }
}

#[test]
fn nothing_passes_without_its_tag() {
    let (key, iv) = ([1; 16], [2; 12]);
    let (_, tag) = run(start("aes-128-gcm", &key, &iv, true), &[b"data"], None).unwrap();
    let tag = tag.unwrap();
    for size in 0..=BLOCK {
        let cipher = start("aes-128-gcm", &key, &iv, false);
        let made = cipher.finish(Some(&tag[..size]));
        assert_eq!(made.err(), Some(Wrong::Tag), "of other bytes, {size}");
        let cipher = start("aes-128-gcm", &key, &iv, true);
        let encrypted = run(cipher, &[b"data"], None).unwrap().0;
        let cipher = start("aes-128-gcm", &key, &iv, false);
        let made = run(cipher, &[&encrypted], Some(&tag[..size]));
        assert_eq!(made.is_ok(), super::is_tag_size(size), "{size}");
    }
    let cipher = start("aes-128-gcm", &key, &iv, false);
    assert_eq!(cipher.finish(None).err(), Some(Wrong::Tag));
    let longer = [tag.as_slice(), &[0]].concat();
    let cipher = start("aes-128-gcm", &key, &iv, false);
    assert_eq!(cipher.finish(Some(&longer)).err(), Some(Wrong::Tag));
}

/// After that the stream would begin again, which gives away what was encrypted.
#[test]
fn gcm_ends_where_its_counter_does() {
    for encrypts in [true, false] {
        let mut cipher = start("aes-128-gcm", &[1; 16], &[2; 12], encrypts);
        let Engine::Gcm(gcm) = &mut cipher.engine else {
            panic!("no GCM");
        };
        gcm.text_size = MOST_TEXT - 20;
        let mut update = |size| cipher.update(vec![0; size]).err();
        assert_eq!(update(21), Some(Wrong::TooMuch));
        assert_eq!(update(20), None);
        assert_eq!(update(0), None);
        assert_eq!(update(1), Some(Wrong::TooMuch));
    }
    let mut cipher = start("aes-128-gcm", &[1; 16], &[2; 12], true);
    if let Engine::Gcm(gcm) = &mut cipher.engine {
        gcm.extra_size = super::MOST_EXTRA - 1;
    }
    assert_eq!(cipher.add_extra(&[0; 2]), Err(Wrong::TooMuch));
    assert_eq!(cipher.add_extra(&[0]), Ok(()));
}

#[test]
fn cbc_takes_its_padding_off() {
    let (key, iv) = ([1; 32], [2; 16]);
    let mut numbers = Numbers(3);
    for size in 0..50 {
        let text = numbers.bytes(size);
        let cipher = start("aes-256-cbc", &key, &iv, true);
        let (made, _) = run(cipher, &numbers.cut(&text), None).unwrap();
        assert_eq!(made.len(), size / BLOCK * BLOCK + BLOCK);
        let cipher = start("aes-256-cbc", &key, &iv, false);
        assert_eq!(run(cipher, &numbers.cut(&made), None), Ok((text, None)));
        let cut = &made[..made.len() - 1];
        let cipher = start("aes-256-cbc", &key, &iv, false);
        assert_eq!(run(cipher, &[cut], None), Err(Wrong::Length));
    }
    let cipher = start("aes-256-cbc", &key, &iv, false);
    assert_eq!(run(cipher, &[&[0; 16]], None), Err(Wrong::Padding));
    let cipher = start("aes-256-cbc", &key, &iv, false);
    assert_eq!(run(cipher, &[], None), Err(Wrong::Length));
}

#[test]
fn wrong_sizes_are_refused() {
    let begin = |name: &str, key: usize, iv: usize| {
        let (key, iv) = (vec![0; key], vec![0; iv]);
        Ciphering::start(Kind::of(name).unwrap(), &key, &iv, true).err()
    };
    for (name, key, iv, expected) in [
        ("AES-128-CBC", 16, 16, None),
        ("aes128", 16, 15, Some(Wrong::Iv)),
        ("aes-256-ctr", 32, 12, Some(Wrong::Iv)),
        ("aes-256-ctr", 16, 16, Some(Wrong::Key)),
        ("id-aes256-gcm", 31, 12, Some(Wrong::Key)),
        ("aes-256-gcm", 32, 0, Some(Wrong::Iv)),
        ("aes-256-gcm", 32, 128, None),
        ("aes-256-gcm", 32, 129, Some(Wrong::Iv)),
    ] {
        assert_eq!(begin(name, key, iv), expected, "{name} {key} {iv}");
    }
    assert!(Kind::of("aes-128").is_none() && Kind::of("").is_none());
}
