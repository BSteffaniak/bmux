//! The functions of the host for keys with two halves, which are `internal/key-pairs.js`. What
//! goes wrong is a number, by which the script finds the error of Node.

use std::rc::Rc;

use bmux_js::{JsResult, Runtime, Value};
use bmux_wipe::WipeOnDrop;
use chacha20::ChaCha20Rng;
use chacha20::rand_core::SeedableRng as _;

use super::crypto::{bytes, hash_of, secret, size};
use super::files::Define;
use crate::host::State;
use crate::keys::sealing::Hiding;
use crate::keys::signing::{Manner, Padding, Salt};
use crate::keys::{Fault, Form, Key, Lock, New, Random, Secret};
use crate::machine::tasks::Task;

fn fault(fault: Fault) -> Value {
    Value::from(fault as u32)
}

fn held(rt: &mut Runtime, state: &State, key: Result<Key, Fault>) -> Value {
    match key {
        Ok(key) => state.held.add(rt, Rc::new(key)),
        Err(error) => fault(error),
    }
}

fn given(rt: &mut Runtime, made: Result<impl AsRef<[u8]>, Fault>) -> JsResult<Value> {
    match made {
        Ok(bytes) => rt.new_uint8_array(bytes.as_ref()),
        Err(error) => Ok(fault(error)),
    }
}

pub fn text(rt: &Runtime, args: &[Value], at: usize) -> String {
    match args.get(at) {
        Some(Value::String(text)) => rt.string_text(*text),
        _ => String::new(),
    }
}

/// The bytes, or `None` for `undefined`.
fn maybe(rt: &mut Runtime, args: &[Value], at: usize) -> JsResult<Option<Secret>> {
    match args.get(at) {
        None | Some(Value::Undefined) => Ok(None),
        Some(_) => secret(rt, args, at).map(Some),
    }
}

/// `(.., salt or undefined for the padding of PKCS #1 1.5, whether it is plain)`
fn manner(args: &[Value], at: usize) -> Manner {
    let padding = match args.get(at) {
        #[allow(clippy::cast_possible_truncation)] // A whole number that fits, or it saturates.
        Some(Value::Number(salt)) => Padding::Pss(Salt::of(*salt as i32).unwrap_or(Salt::Auto)),
        _ => Padding::Pkcs1,
    };
    Manner {
        padding,
        plain: matches!(args.get(at + 1), Some(Value::Bool(true))),
    }
}

pub fn define(define: &mut Define<'_>) {
    define_making(define);
    define_reading(define);
    define_writing(define);
    define_signing(define);
    define_sealing(define);
}

fn define_making(define: &mut Define<'_>) {
    // `(kind, curve, bits, exponent)`
    define.add_long("makeKey", |rt, state, args| {
        let (bits, exponent) = (size(args, 2), size(args, 3));
        let exponent = u32::try_from(exponent).unwrap_or_default();
        let new = New::of(&text(rt, args, 0), &text(rt, args, 1), bits, exponent);
        // There is no system on the other thread: what it gives here is the start of a stream
        // that nobody can know without it.
        let mut seed = WipeOnDrop::new([0; 32]);
        let seeded = state.machine.fill_random(&mut *seed);
        let task = Task::computing(move || {
            seeded?;
            let mut random = ChaCha20Rng::from_seed(*seed);
            Ok(new
                .ok_or(Fault::Unsupported)
                .and_then(|new| new.make(&mut random)))
        });
        Ok((bits.max(1), task, |rt: &mut Runtime, state: &State, key| {
            Ok(held(rt, state, key))
        }))
    });
}

fn define_reading(define: &mut Define<'_>) {
    // `(bytes or text, whether it shall be private, form, password)`
    define.now("readKey", |rt, state, args| {
        let (key, password) = (secret(rt, args, 0)?, maybe(rt, args, 3)?);
        let form = Form::of(&text(rt, args, 2));
        let password = password.as_ref().map(|password| password.as_slice());
        let key = form.ok_or(Fault::Unsupported).and_then(|form| {
            if matches!(args.get(1), Some(Value::Bool(true))) {
                Key::read_private(&key, form, password)
            } else {
                Key::read_public(&key, form, password)
            }
        });
        Ok(held(rt, state, key))
    });
    // `(n, e)` or `(n, e, d, p, q, dp, dq, qi)`
    define.now("keyOfRsa", |rt, state, args| {
        let parts = (0..args.len()).map(|at| secret(rt, args, at));
        let parts = parts.collect::<JsResult<Vec<_>>>()?;
        Ok(held(rt, state, Key::of_rsa_parts(&parts)))
    });
    // `(curve, x, y, d)`
    define.now("keyOfCurve", |rt, state, args| {
        let (x, y) = (bytes(rt, args, 1)?, bytes(rt, args, 2)?);
        let (curve, d) = (text(rt, args, 0), maybe(rt, args, 3)?);
        let d = d.as_ref().map(|d| d.as_slice());
        Ok(held(rt, state, Key::of_ec_parts(&curve, &x, &y, d)))
    });
    // `(x, d)`
    define.now("keyOfEd25519", |rt, state, args| {
        let (x, d) = (bytes(rt, args, 0)?, maybe(rt, args, 1)?);
        let d = d.as_ref().map(|d| d.as_slice());
        Ok(held(rt, state, Key::of_ed25519_parts(&x, d)))
    });
    define.now("publicKeyOf", |rt, state, args| {
        let Some(key) = state.held.get::<Key>(rt, args.first()) else {
            return Ok(Value::Undefined);
        };
        Ok(held(rt, state, Ok(Key::Public(key.public()))))
    });
}

fn define_writing(define: &mut Define<'_>) {
    // `(key)`: its kind, curve, bits and exponent.
    define.now("aboutKey", |rt, state, args| {
        let Some(key) = state.held.get::<Key>(rt, args.first()) else {
            return Ok(Value::Undefined);
        };
        let about = key.about();
        let exponent = about.exponent.iter();
        let exponent = exponent.fold(0.0, |all: f64, byte| all.mul_add(256.0, f64::from(*byte)));
        let kind = rt.string_value(about.kind);
        let curve = about
            .curve
            .map_or(Value::Undefined, |curve| rt.string_value(curve));
        let all = vec![kind, curve, about.bits.into(), Value::Number(exponent)];
        Ok(Value::Object(rt.new_array(all)))
    });
    define.now("samePublicKey", |rt, state, args| {
        let [one, other] = [0, 1].map(|at| state.held.get::<Key>(rt, args.get(at)));
        let same = one
            .zip(other)
            .is_some_and(|(one, other)| one.is_pair_of(&other));
        Ok(Value::Bool(same))
    });
    // `(key, form, whether as text, cipher, password)`
    define.now("writeKey", |rt, state, args| {
        let key = state.held.get::<Key>(rt, args.first());
        let (Some(key), Some(form)) = (key, Form::of(&text(rt, args, 1))) else {
            return Ok(fault(Fault::Unsupported));
        };
        let (cipher, password) = (text(rt, args, 3), maybe(rt, args, 4)?);
        let lock = password.as_ref().map(|password| Lock {
            cipher: &cipher,
            password,
        });
        let random = &mut Random(|bytes: &mut [u8]| state.machine.fill_random(bytes));
        if matches!(args.get(2), Some(Value::Bool(true))) {
            return Ok(match key.write_pem(form, lock.as_ref(), random) {
                Ok(text) => rt.string_value(&text),
                Err(error) => fault(error),
            });
        }
        given(rt, key.write(form, lock.as_ref(), random).map(Bytes))
    });
    // `(key)`: its numbers in the order in which JSON has them, each after its length in four
    // bytes.
    define.now("partsOfKey", |rt, state, args| {
        let key = state.held.get::<Key>(rt, args.first());
        let parts = key.ok_or(Fault::Unsupported).and_then(|key| key.parts());
        let all = parts.map(|parts| {
            let size = parts.iter().map(|part| part.len() + 4).sum();
            let mut all = Secret::new(Vec::with_capacity(size));
            for part in &parts {
                let size = u32::try_from(part.len()).unwrap_or(u32::MAX);
                all.extend_from_slice(&size.to_be_bytes());
                all.extend_from_slice(part);
            }
            Bytes(all)
        });
        given(rt, all)
    });
}

/// A `Secret` as what it has.
struct Bytes(WipeOnDrop<Vec<u8>>);

impl AsRef<[u8]> for Bytes {
    fn as_ref(&self) -> &[u8] {
        &self.0
    }
}

/// `(.., hash of OAEP or undefined for the other padding, label)`
fn hiding(rt: &mut Runtime, args: &[Value], at: usize) -> JsResult<Result<Hiding, Fault>> {
    if matches!(args.get(at), None | Some(Value::Undefined)) {
        return Ok(Ok(Hiding::Pkcs1));
    }
    let label = maybe(rt, args, at + 1)?;
    let label = label.map(|label| label.to_vec()).unwrap_or_default();
    let hash = hash_of(rt, args, at).ok_or(Fault::OtherDigest);
    Ok(hash.map(|hash| Hiding::Oaep(hash, label)))
}

fn define_sealing(define: &mut Define<'_>) {
    // `(key, bytes, hash, label)`, both.
    define.now("sealBytes", |rt, state, args| {
        let (text, hiding) = (secret(rt, args, 1)?, hiding(rt, args, 2)?);
        let key = state.held.get::<Key>(rt, args.first());
        let random = &mut Random(|bytes: &mut [u8]| state.machine.fill_random(bytes));
        let key = key.ok_or(Fault::Unsupported);
        let sealed = key.and_then(|key| key.seal(hiding?, &text, random));
        given(rt, sealed)
    });
    define.now("openBytes", |rt, state, args| {
        let (sealed, hiding) = (bytes(rt, args, 1)?, hiding(rt, args, 2)?);
        let key = state.held.get::<Key>(rt, args.first());
        let random = &mut Random(|bytes: &mut [u8]| state.machine.fill_random(bytes));
        let key = key.ok_or(Fault::Unsupported);
        let text = key.and_then(|key| key.open(hiding?, &sealed, random));
        given(rt, text.map(Bytes))
    });
}

fn define_signing(define: &mut Define<'_>) {
    // `(key, hash, what it gave, salt, plain)`
    define.now("signHash", |rt, state, args| {
        let key = state.held.get::<Key>(rt, args.first());
        let digest = bytes(rt, args, 2)?;
        let (Some(key), Some(hash)) = (key, hash_of(rt, args, 1)) else {
            return Ok(fault(Fault::Unsupported));
        };
        let random = &mut Random(|bytes: &mut [u8]| state.machine.fill_random(bytes));
        given(rt, key.sign(hash, &digest, manner(args, 3), random))
    });
    // `(key, hash, what it gave, signature, salt, plain)`
    define.now("verifyHash", |rt, state, args| {
        let key = state.held.get::<Key>(rt, args.first());
        let (digest, signature) = (bytes(rt, args, 2)?, bytes(rt, args, 3)?);
        let (Some(key), Some(hash)) = (key, hash_of(rt, args, 1)) else {
            return Ok(fault(Fault::Unsupported));
        };
        let is_right = key.verify(hash, &digest, &signature, manner(args, 4));
        Ok(is_right.map_or_else(fault, Value::Bool))
    });
    // `(key, bytes)`
    define.now("signBytes", |rt, state, args| {
        let key = state.held.get::<Key>(rt, args.first());
        let data = bytes(rt, args, 1)?;
        let key = key.ok_or(Fault::Unsupported);
        given(rt, key.and_then(|key| key.sign_all(&data)))
    });
    // `(key, bytes, signature)`
    define.now("verifyBytes", |rt, state, args| {
        let key = state.held.get::<Key>(rt, args.first());
        let (data, signature) = (bytes(rt, args, 1)?, bytes(rt, args, 2)?);
        let key = key.ok_or(Fault::Unsupported);
        let is_right = key.and_then(|key| key.verify_all(&data, &signature));
        Ok(is_right.map_or_else(fault, Value::Bool))
    });
}
