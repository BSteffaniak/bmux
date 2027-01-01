use super::signing::{Manner, Padding, Salt};
use super::{Fault, Form, Key, Lock, Private, Public, Random, Secret, padded};
use crate::digests::Hash;

const PLAIN: Manner = Manner {
    padding: Padding::Pkcs1,
    plain: true,
};

fn unhex(text: &str) -> Vec<u8> {
    let digits = text.as_bytes().chunks(2);
    digits
        .map(|pair| u8::from_str_radix(std::str::from_utf8(pair).unwrap(), 16).unwrap())
        .collect()
}

/// Numbers that are always the same, and look random.
fn numbers() -> impl FnMut() -> usize {
    let mut seed = 1_u32;
    move || {
        seed ^= seed << 13;
        seed ^= seed >> 17;
        seed ^= seed << 5;
        usize::try_from(seed).unwrap()
    }
}

fn counted() -> Random<impl FnMut(&mut [u8]) -> std::io::Result<()>> {
    let mut next = numbers();
    Random(move |bytes: &mut [u8]| {
        bytes.fill_with(|| next().to_le_bytes()[1]);
        Ok(())
    })
}

fn none() -> Random<impl FnMut(&mut [u8]) -> std::io::Result<()>> {
    Random(|_: &mut [u8]| Err(std::io::Error::other("none today")))
}

fn digest(hash: Hash, bytes: &[u8]) -> Vec<u8> {
    let mut running = hash.start();
    running.update(bytes);
    running.finish(hash.size()).unwrap()
}

/// The keys of RFC 6979, A.2.5 to A.2.7: the curve, the private number and the point.
const CURVES: [(&str, &str, &str, &str); 3] = [
    (
        "P-256",
        "c9afa9d845ba75166b5c215767b1d6934e50c3db36e89b127b8a622b120f6721",
        "60fed4ba255a9d31c961eb74c6356d68c049b8923b61fa6ce669622e60f29fb6",
        "7903fe1008b8bc99a41ae9e95628bc64f2f1b20c2d7e9f5177a3c294d4462299",
    ),
    (
        "P-384",
        "6b9d3dad2e1b8c1c05b19875b6659f4de23c3b667bf297ba9aa47740787137d896d5724e4c70a825f872c9ea60d2edf5",
        "ec3a4e415b4e19a4568618029f427fa5da9a8bc4ae92e02e06aae5286b300c64def8f0ea9055866064a254515480bc13",
        "8015d9b72d7d57244ea8ef9ac0c621896708a59367f9dfb9f54ca84b3f1c9db1288b231c3ae0d4fe7344fd2533264720",
    ),
    (
        "P-521",
        "00fad06daa62ba3b25d2fb40133da757205de67f5bb0018fee8c86e1b68c7e75caa896eb32f1f47c70855836a6d16fcc1466f6d8fbec67db89ec0c08b0e996b83538",
        "01894550d0785932e00eaa23b694f213f8c3121f86dc97a04e5a7167db4e5bcd371123d46e45db6b5d5370a7f20fb633155d38ffa16d2bd761dcac474b9a2f5023a4",
        "00493101c962cd4d2fddf782285e64584139c2f91b47f87ff82354d6630f746a28a0db25741b5b34a828008b22acc23f924faafbd4d33f81ea66956dfeaa2bfdfcf5",
    ),
];

fn of_curve(name: &str) -> Key {
    let (_, d, x, y) = CURVES.iter().find(|key| key.0 == name).unwrap();
    Key::of_ec_parts(name, &unhex(x), &unhex(y), Some(&unhex(d))).unwrap()
}

/// The signatures of "sample" in RFC 6979: some hashes are much shorter than the key, and some
/// longer.
#[test]
fn ecdsa_is_that_of_its_standard() {
    for (curve, hash, r, s) in [
        (
            "P-256",
            "sha1",
            "61340c88c3aaebeb4f6d667f672ca9759a6ccaa9fa8811313039ee4a35471d32",
            "6d7f147dac089441bb2e2fe8f7a3fa264b9c475098fdcf6e00d7c996e1b8b7eb",
        ),
        (
            "P-256",
            "sha256",
            "efd48b2aacb6a8fd1140dd9cd45e81d69d2c877b56aaf991c34d0ea84eaf3716",
            "f7cb1c942d657c41d436c7a1b6e29f65f3e900dbb9aff4064dc4ab2f843acda8",
        ),
        (
            "P-256",
            "sha512",
            "8496a60b5e9b47c825488827e0495b0e3fa109ec4568fd3f8d1097678eb97f00",
            "2362ab1adbe2b8adf9cb9edab740ea6049c028114f2460f96554f61fae3302fe",
        ),
        (
            "P-384",
            "sha1",
            "ec748d839243d6fbef4fc5c4859a7dffd7f3abddf72014540c16d73309834fa37b9ba002899f6fda3a4a9386790d4eb2",
            "a3bcfa947beef4732bf247ac17f71676cb31a847b9ff0cbc9c9ed4c1a5b3facf26f49ca031d4857570ccb5ca4424a443",
        ),
        (
            "P-384",
            "sha384",
            "94edbb92a5ecb8aad4736e56c691916b3f88140666ce9fa73d64c4ea95ad133c81a648152e44acf96e36dd1e80fabe46",
            "99ef4aeb15f178cea1fe40db2603138f130e740a19624526203b6351d0a3a94fa329c145786e679e7b82c71a38628ac8",
        ),
        (
            "P-384",
            "sha512",
            "ed0959d5880ab2d869ae7f6c2915c6d60f96507f9cb3e047c0046861da4a799cfe30f35cc900056d7c99cd7882433709",
            "512c8cceee3890a84058ce1e22dbc2198f42323ce8aca9135329f03c068e5112dc7cc3ef3446defceb01a45c2667fdd5",
        ),
        (
            "P-521",
            "sha1",
            "00343b6ec45728975ea5cba6659bbb6062a5ff89eea58be3c80b619f322c87910fe092f7d45bb0f8eee01ed3f20babec079d202ae677b243ab40b5431d497c55d75d",
            "00e7b0e675a9b24413d448b8cc119d2bf7b2d2df032741c096634d6d65d0dbe3d5694625fb9e8104d3b842c1b0e2d0b98bea19341e8676aef66ae4eba3d5475d5d16",
        ),
        (
            "P-521",
            "sha256",
            "01511bb4d675114fe266fc4372b87682baecc01d3cc62cf2303c92b3526012659d16876e25c7c1e57648f23b73564d67f61c6f14d527d54972810421e7d87589e1a7",
            "004a171143a83163d6df460aaf61522695f207a58b95c0644d87e52aa1a347916e4f7a72930b1bc06dbe22ce3f58264afd23704cbb63b29b931f7de6c9d949a7ecfc",
        ),
        (
            "P-521",
            "sha512",
            "00c328fafcbd79dd77850370c46325d987cb525569fb63c5d3bc53950e6d4c5f174e25a1ee9017b5d450606add152b534931d7d4e8455cc91f9b15bf05ec36e377fa",
            "00617cce7cf5064806c467f678d3b4080d6f1cc50af26ca209417308281b68af282623eaa63e5b5c0723d8b8c37ff0777b1a20f8ccb1dccc43997f1ee0e44da4a67a",
        ),
    ] {
        let (key, hash) = (of_curve(curve), Hash::of(hash).unwrap());
        let mut digest = digest(hash, b"sample");
        let signature = key.sign(hash, &digest, PLAIN, &mut none()).unwrap();
        let expected = unhex(&format!("{r}{s}"));
        assert_eq!(
            key.verify(hash, &digest, &expected, PLAIN),
            Ok(true),
            "{curve} {hash:?}"
        );
        // The secret number is made with the hash that belongs to the curve, so that only with
        // that one the signature is the same one.
        let own = [
            ("P-256", Hash::Sha256),
            ("P-384", Hash::Sha384),
            ("P-521", Hash::Sha512),
        ];
        assert_eq!(
            signature == expected,
            own.contains(&(curve, hash)),
            "{curve} {hash:?}"
        );
        assert_eq!(key.verify(hash, &digest, &signature, PLAIN), Ok(true));
        let as_der = Manner {
            plain: false,
            ..PLAIN
        };
        assert_eq!(key.verify(hash, &digest, &signature, as_der), Ok(false));
        let other = key.sign(hash, &digest, as_der, &mut none()).unwrap();
        assert_eq!(key.verify(hash, &digest, &other, as_der), Ok(true));
        assert_eq!(key.verify(hash, &digest, &other, PLAIN), Ok(false));
        digest[0] ^= 1;
        assert_eq!(key.verify(hash, &digest, &signature, PLAIN), Ok(false));
    }
}

/// The first three of RFC 8032, 7.1.
#[test]
fn ed25519_is_that_of_its_standard() {
    for (d, x, message, signature) in [
        (
            "9d61b19deffd5a60ba844af492ec2cc44449c5697b326919703bac031cae7f60",
            "d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a",
            "",
            "e5564300c360ac729086e2cc806e828a84877f1eb8e5d974d873e065224901555fb8821590a33bacc61e39701cf9b46bd25bf5f0595bbe24655141438e7a100b",
        ),
        (
            "4ccd089b28ff96da9db6c346ec114e0f5b8a319f35aba624da8cf6ed4fb8a6fb",
            "3d4017c3e843895a92b70aa74d1b7ebc9c982ccf2ec4968cc0cd55f12af4660c",
            "72",
            "92a009a9f0d4cab8720e820b5f642540a2b27b5416503f8fb3762223ebdb69da085ac1e43e15996e458f3613d0f11d8c387b2eaeb4302aeeb00d291612bb0c00",
        ),
        (
            "c5aa8df43f9f837bedb7442f31dcb7b166d38535076f094b85ce3a2e0b4458f7",
            "fc51cd8e6218a1a38da47ed00230f0580816ed13ba3303ac5deb911548908025",
            "af82",
            "6291d657deec24024827e69c3abe01a30ce548a284743a445e3680d7db5ac3ac18ff9b538d16f290ae67f760984dc6594a7c15e9716ed28dc027beceea1ec40a",
        ),
    ] {
        let (d, x, message) = (unhex(d), unhex(x), unhex(message));
        let key = Key::of_ed25519_parts(&x, Some(&d)).unwrap();
        assert_eq!(key.parts().unwrap()[0].as_slice(), x);
        let made = key.sign_all(&message).unwrap();
        assert_eq!(made, unhex(signature));
        let public = Key::of_ed25519_parts(&x, None).unwrap();
        assert_eq!(public.verify_all(&message, &made), Ok(true));
        assert_eq!(public.verify_all(b"other", &made), Ok(false));
        assert_eq!(public.verify_all(&message, &made[1..]), Ok(false));
        assert_eq!(public.sign_all(&message), Err(Fault::Unsupported));
    }
}

/// An RSA key with 1024 bits, made of bytes that are always the same.
fn rsa() -> Key {
    Key::Private(Private::Rsa(Box::new(
        rsa::PrivateKey::new(&mut counted(), 1024).unwrap(),
    )))
}

#[test]
fn rsa_signs_with_both_paddings() {
    let (key, hash) = (rsa(), Hash::Sha256);
    let digest = digest(hash, b"sample");
    let most = 128 - 32 - 2;
    let manner = |padding| Manner {
        padding,
        plain: false,
    };
    let [auto, whole] = [Salt::Auto, Salt::Digest].map(|salt| manner(Padding::Pss(salt)));
    for (salt, size) in [
        (Salt::Auto, most),
        (Salt::Most, most),
        (Salt::Digest, 32),
        (Salt::DigestOrMost, 32),
        (Salt::Bytes(0), 0),
        (Salt::Bytes(most), most),
    ] {
        let signature = key
            .sign(hash, &digest, manner(Padding::Pss(salt)), &mut counted())
            .unwrap();
        let verify = |manner| key.verify(hash, &digest, &signature, manner);
        assert_eq!(verify(manner(Padding::Pss(Salt::Bytes(size)))), Ok(true));
        assert_eq!(verify(auto), Ok(true));
        assert_eq!(verify(whole), Ok(size == 32));
        assert_eq!(verify(manner(Padding::Pkcs1)), Ok(false));
    }
    let one = manner(Padding::Pkcs1);
    let signature = key.sign(hash, &digest, one, &mut counted()).unwrap();
    assert_eq!(key.verify(hash, &digest, &signature, one), Ok(true));
    assert_eq!(key.verify(hash, &digest, &signature, auto), Ok(false));
    let long = manner(Padding::Pss(Salt::Bytes(most + 1)));
    let refused = key.sign(hash, &digest, long, &mut counted());
    assert_eq!(refused, Err(Fault::LongSalt));
    let refused = key.sign(Hash::Blake2s256, &digest, one, &mut counted());
    assert_eq!(refused, Err(Fault::OtherDigest));
    // Blinding is not left out when there is nothing to blind with.
    for manner in [one, auto] {
        let refused = key.sign(hash, &digest, manner, &mut none());
        assert_eq!(refused, Err(Fault::NoRandom));
    }
}

#[test]
fn what_is_written_is_read_again() {
    let keys = ["P-256", "P-384", "P-521"].map(of_curve);
    let ed25519 = Key::of_ed25519_parts(&[], Some(&[7; 32])).unwrap();
    for key in keys.into_iter().chain([ed25519, rsa()]) {
        let public = Key::Public(key.public());
        for form in [Form::Pkcs8, Form::Pkcs1, Form::Sec1] {
            let Ok(bytes) = key.write(form, None, &mut none()) else {
                continue;
            };
            let again = Key::read_private(&bytes, form, None).unwrap();
            assert!(again.is_pair_of(&key));
            assert_eq!(
                again.write(form, None, &mut none()).unwrap().as_slice(),
                bytes.as_slice()
            );
            assert!(Key::read_private(&bytes[..bytes.len() - 1], form, None).is_err());
            let text = key.write_pem(form, None, &mut none()).unwrap();
            let again = Key::read_private(text.as_bytes(), Form::Pem, None).unwrap();
            assert_eq!(
                again.write(form, None, &mut none()).unwrap().as_slice(),
                bytes.as_slice()
            );
            for cipher in ["aes-128-cbc", "aes-192-cbc", "aes-256-cbc", "des-ede3-cbc"] {
                let password = &b"secret"[..];
                let lock = Lock { cipher, password };
                let text = key.write_pem(form, Some(&lock), &mut counted());
                if cipher.starts_with("des") && form == Form::Pkcs8 {
                    assert_eq!(text.err(), Some(Fault::NoCipher));
                    continue;
                }
                let text = text.unwrap();
                let read = |password| Key::read_private(text.as_bytes(), Form::Pem, password);
                assert!(read(Some(password)).unwrap().is_pair_of(&key));
                assert_eq!(read(None).err(), Some(Fault::NoPassword));
                let long = [b'x'; 1025];
                assert_eq!(read(Some(&long)).err(), Some(Fault::LongPassword));
                let unlocked = key.write_pem(form, Some(&lock), &mut none());
                assert_eq!(unlocked.err(), Some(Fault::NoRandom));
            }
        }
        for form in [Form::Spki, Form::Pkcs1] {
            let Ok(bytes) = public.write(form, None, &mut none()) else {
                continue;
            };
            let again = Key::read_public(&bytes, form, None).unwrap();
            assert!(again.is_pair_of(&key));
            let text = public.write_pem(form, None, &mut none()).unwrap();
            let again = Key::read_public(text.as_bytes(), Form::Pem, None).unwrap();
            assert!(again.is_pair_of(&key));
        }
        assert!(public.write(Form::Pkcs8, None, &mut none()).is_err());
    }
}

/// Any bytes are a key or an error, never a panic.
#[test]
fn broken_keys_are_errors() {
    let mut next = numbers();
    let forms = [Form::Pem, Form::Pkcs8, Form::Pkcs1, Form::Sec1, Form::Spki];
    for key in [of_curve("P-256"), of_curve("P-521"), rsa()] {
        let whole = key.write(Form::Pkcs8, None, &mut none()).unwrap();
        let public = Key::Public(key.public());
        let public = public.write(Form::Spki, None, &mut none()).unwrap();
        let text = key.write_pem(Form::Pkcs8, None, &mut none()).unwrap();
        for bytes in [&whole[..], &public[..], text.as_bytes()] {
            for _ in 0..200 {
                let mut bytes = bytes.to_vec();
                for _ in 0..=next() % 3 {
                    let at = next() % bytes.len();
                    bytes[at] = next().to_le_bytes()[0];
                }
                for form in forms {
                    let _ = Key::read_private(&bytes, form, None);
                    let _ = Key::read_public(&bytes, form, Some(b"x"));
                }
            }
        }
    }
}

#[test]
fn numbers_of_other_keys_are_refused() {
    let [(curve, d, x, y), (_, _, _, other)] = [CURVES[0], CURVES[1]];
    let [d, x, y] = [d, x, y].map(unhex);
    assert!(Key::of_ec_parts(curve, &x, &unhex(&other[..64]), None).is_err());
    assert!(Key::of_ec_parts(curve, &x, &y, Some(&[1])).is_err());
    assert!(Key::of_ec_parts(curve, &x, &y, Some(&[0])).is_err());
    assert!(Key::of_ec_parts(curve, &x, &y, Some(&[255; 32])).is_err());
    assert!(Key::of_ec_parts(curve, &x, &y, Some(&[&[0][..], &d].concat())).is_ok());
    assert!(padded(&[1; 33], 32).is_err());
    let parts = rsa().parts().unwrap();
    assert!(Key::of_rsa_parts(&parts).is_ok());
    for at in 0..5 {
        let mut parts = rsa().parts().unwrap();
        parts[at] = Secret::new(vec![3]);
        assert!(Key::of_rsa_parts(&parts).is_err(), "{at}");
    }
    assert!(Key::of_rsa_parts(&parts[..3]).is_err());
    // An even modulus, and one that is too small.
    for modulus in [vec![2; 128], vec![3; 32], vec![3; 4096]] {
        let parts = [modulus, vec![1, 0, 1]].map(Secret::new);
        assert!(Key::of_rsa_parts(&parts).is_err());
    }
    assert!(matches!(of_curve("P-256").public(), Public::Ec(_)));
}
