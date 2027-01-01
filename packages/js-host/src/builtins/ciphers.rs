//! The functions of the host for ciphers, which are `internal/ciphers.js`. What goes wrong is a
//! number, by which the script finds the error of Node.

use std::cell::RefCell;
use std::rc::Rc;

use bmux_js::{Runtime, Value};

use super::crypto::{bytes, secret};
use super::files::Define;
use super::keys::text;
use crate::ciphers::{Ciphering, Kind, Mode, Wrong, is_tag_size};

type Held = RefCell<Ciphering>;

fn wrong(wrong: Wrong) -> Value {
    Value::from(wrong as u32)
}

fn flag(args: &[Value], at: usize) -> bool {
    matches!(args.get(at), Some(Value::Bool(true)))
}

fn list(rt: &mut Runtime, values: Vec<Value>) -> Value {
    Value::Object(rt.new_array(values))
}

#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // It saturates.
fn size(args: &[Value], at: usize) -> usize {
    match args.get(at) {
        Some(Value::Number(size)) => *size as usize,
        _ => 0,
    }
}

pub fn define(define: &mut Define<'_>) {
    define.now("cipherNames", |rt, _, _| {
        let names = Kind::names();
        let names = names.iter().map(|name| rt.string_value(name)).collect();
        Ok(list(rt, names))
    });
    // `(name or number)`: what OpenSSL calls it, its number and mode, and the size of its key.
    define.now("aboutCipher", |rt, _, args| {
        let kind = match args.first() {
            Some(Value::String(name)) => Kind::of(&rt.string_text(*name)),
            _ => u32::try_from(size(args, 0)).ok().and_then(Kind::of_number),
        };
        let Some(kind) = kind else {
            return Ok(Value::Undefined);
        };
        let mode = match kind.mode {
            Mode::Cbc => "cbc",
            Mode::Ctr => "ctr",
            Mode::Gcm => "gcm",
        };
        let (name, mode) = (rt.string_value(kind.own_name), rt.string_value(mode));
        let key = u32::try_from(kind.key).unwrap_or_default();
        Ok(list(rt, vec![name, kind.number.into(), mode, key.into()]))
    });
    // `(name or number, size)`
    define.now("takesIv", |rt, _, args| {
        let kind = Kind::of(&text(rt, args, 0));
        Ok(Value::Bool(
            kind.is_some_and(|kind| kind.takes_iv(size(args, 1))),
        ))
    });
    define.now("isTagSize", |_, _, args| {
        Ok(Value::Bool(is_tag_size(size(args, 0))))
    });
    // `(name, key, start value, whether it encrypts)`
    define.now("startCipher", |rt, state, args| {
        let (key, iv) = (secret(rt, args, 1)?, bytes(rt, args, 2)?);
        let kind = Kind::of(&text(rt, args, 0)).ok_or(Wrong::Name);
        let made = kind.and_then(|kind| Ciphering::start(kind, &key, &iv, flag(args, 3)));
        Ok(match made {
            Ok(made) => state.held.add(rt, Rc::new(Held::new(made))),
            Err(error) => wrong(error),
        })
    });
    // `(cipher, whether)`
    define.now("padCipher", |rt, state, args| {
        if let Some(cipher) = state.held.get::<Held>(rt, args.first()) {
            cipher.borrow_mut().pad(flag(args, 1));
        }
        Ok(Value::Undefined)
    });
    // `(cipher, bytes)`
    define.now("extraOfCipher", |rt, state, args| {
        let bytes = bytes(rt, args, 1)?;
        let cipher = state.held.get::<Held>(rt, args.first());
        let added = cipher.map(|cipher| cipher.borrow_mut().add_extra(&bytes));
        Ok(added.map_or(Value::Undefined, |added| {
            added.map_or_else(wrong, |()| Value::Undefined)
        }))
    });
    // `(cipher, bytes)`
    define.now("updateCipher", |rt, state, args| {
        let bytes = bytes(rt, args, 1)?;
        let Some(cipher) = state.held.get::<Held>(rt, args.first()) else {
            return Ok(Value::Undefined);
        };
        let made = cipher.borrow_mut().update(bytes);
        match made {
            Ok(made) => rt.new_uint8_array(&made),
            Err(error) => Ok(wrong(error)),
        }
    });
    // `(cipher, tag)`: the last bytes and the tag, or what is wrong. It is over then.
    define.now("finishCipher", |rt, state, args| {
        let tag = match args.get(1) {
            None | Some(Value::Undefined) => None,
            Some(_) => Some(bytes(rt, args, 1)?),
        };
        let cipher = state.held.take::<Held>(rt, args.first());
        let Some(cipher) = cipher.and_then(Rc::into_inner) else {
            return Ok(Value::Undefined);
        };
        match cipher.into_inner().finish(tag.as_deref()) {
            Ok((last, tag)) => {
                let roots = rt.root_table();
                let last = rt.new_uint8_array(&last)?;
                let last = roots.root(last);
                let tag = match tag {
                    Some(tag) => rt.new_uint8_array(&tag)?,
                    None => Value::Undefined,
                };
                let last = last.value();
                Ok(list(rt, vec![last, tag]))
            }
            Err(error) => Ok(wrong(error)),
        }
    });
}
