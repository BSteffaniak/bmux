//! The functions of the host under Node's `crypto`: hashes, keys made of passwords, random bytes.
//! `crypto.js` checks what scripts give; what is wrong here all the same is an answer, not a
//! panic.

use std::cell::RefCell;
use std::io;
use std::rc::Rc;

use bmux_js::value::Throw;
use bmux_js::{JsResult, Runtime, Value};
use bmux_wipe::WipeOnDrop;
use subtle::ConstantTimeEq as _;

use super::files::{Define, given};
use super::{Unreachable, copied, reach};
use crate::digests::{Hash, NAMES, Running, ScryptCost};
use crate::host::State;
use crate::keys::Secret;
use crate::machine::tasks::Task;

/// A hash under way.
type Hashing = RefCell<Running>;

fn hashing(rt: &mut Runtime, state: &State, hash: Option<Running>) -> Value {
    hash.map_or(Value::Undefined, |hash| {
        state.held.add(rt, Rc::new(Hashing::new(hash)))
    })
}

/// A whole number that is not negative, as `crypto.js` checked; 0 otherwise.
#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // It saturates.
fn whole(args: &[Value], at: usize) -> u64 {
    match args.get(at) {
        Some(Value::Number(number)) => *number as u64,
        _ => 0,
    }
}

fn small(args: &[Value], at: usize) -> u32 {
    u32::try_from(whole(args, at)).unwrap_or(u32::MAX)
}

pub fn size(args: &[Value], at: usize) -> usize {
    usize::try_from(whole(args, at)).unwrap_or(usize::MAX)
}

/// The bytes of a view or buffer, or of text as UTF-8.
pub fn bytes(rt: &mut Runtime, args: &[Value], at: usize) -> JsResult<Vec<u8>> {
    match args.get(at) {
        Some(Value::String(text)) => Ok(rt.string_text(*text).into_bytes()),
        value => copied(rt, value),
    }
}

pub fn hash_of(rt: &Runtime, args: &[Value], at: usize) -> Option<Hash> {
    match args.get(at) {
        Some(Value::String(name)) => Hash::of(&rt.string_text(*name)),
        _ => None,
    }
}

pub fn secret(rt: &mut Runtime, args: &[Value], at: usize) -> JsResult<Secret> {
    bytes(rt, args, at).map(WipeOnDrop::new)
}

/// Makes a value of a key.
type Give = fn(&mut Runtime, &State, Secret) -> JsResult<Value>;

/// Work on another thread that makes a key, and that it takes `weight` bytes.
#[allow(clippy::unnecessary_wraps)] // What `add_long` wants.
fn heavy(
    weight: usize,
    make: Option<impl FnOnce() -> io::Result<Vec<u8>> + Send + 'static>,
) -> JsResult<(usize, Task<Secret>, Give)> {
    let task = make.map_or_else(
        || Task::ready(Err(io::ErrorKind::InvalidInput.into())),
        |make| Task::computing(move || make().map(WipeOnDrop::new)),
    );
    Ok((weight.max(1), task, |rt, _, key| rt.new_uint8_array(&key)))
}

/// The object with the functions.
pub fn functions(rt: &mut Runtime, state: &Rc<State>) -> Value {
    Define::object(rt, state, |define| {
        define_hashes(define);
        define_keys(define);
        define_random(define);
        super::ciphers::define(define);
        super::keys::define(define);
    })
}

fn define_hashes(define: &mut Define<'_>) {
    define.now("names", |rt, _, _| {
        let names = NAMES.iter().map(|name| rt.string_value(name));
        let names = names.collect();
        Ok(Value::Object(rt.new_array(names)))
    });
    // `(name)`: how many bytes it gives, negative if it can give any number; `undefined` when
    // there is none of that name.
    define.now("sizeOf", |rt, _, args| {
        Ok(hash_of(rt, args, 0).map_or(Value::Undefined, |hash| {
            let size = f64::from(u32::try_from(hash.size()).unwrap_or(0));
            Value::Number(if hash.has_any_size() { -size } else { size })
        }))
    });
    // `(name, key)`: a hash under way, with a key HMAC; `undefined` when there is none.
    define.now("start", |rt, state, args| {
        let hash = match (hash_of(rt, args, 0), args.get(1)) {
            (Some(hash), None | Some(Value::Undefined)) => Some(hash.start()),
            (Some(hash), Some(_)) => hash.keyed(&secret(rt, args, 1)?),
            (None, _) => None,
        };
        Ok(hashing(rt, state, hash))
    });
    // `(hash, text or bytes)`
    define.now("update", |rt, state, args| {
        let Some(hash) = state.held.get::<Hashing>(rt, args.first()) else {
            return Ok(Value::Undefined);
        };
        match args.get(1) {
            Some(Value::String(text)) => hash.borrow_mut().update(rt.string_text(*text).as_bytes()),
            value => match reach(rt, value) {
                Ok(bytes) => hash.borrow_mut().update(&bytes),
                Err(_) => return Err(Unreachable::thrown(rt)),
            },
        }
        Ok(Value::Undefined)
    });
    define.now("copy", |rt, state, args| {
        let hash = state.held.get::<Hashing>(rt, args.first());
        let copy = hash.and_then(|hash| hash.borrow().copy());
        Ok(hashing(rt, state, copy))
    });
    // `(hash, size)`: its bytes. It is over then.
    define.now("finish", |rt, state, args| {
        let hash = state.held.take::<Hashing>(rt, args.first());
        let hash = hash.and_then(Rc::into_inner).map(RefCell::into_inner);
        let bytes = hash.map(|hash| hash.finish(size(args, 1)));
        match bytes.transpose() {
            Ok(bytes) => rt.new_uint8_array(&bytes.unwrap_or_default()),
            Err(_) => Err(no_memory(rt)),
        }
    });
    // Of bytes with the same length.
    define.now("equal", |rt, _, args| {
        let same = match (reach(rt, args.first()), reach(rt, args.get(1))) {
            (Ok(a), Ok(b)) => a.ct_eq(&b).into(),
            _ => return Err(Unreachable::thrown(rt)),
        };
        Ok(Value::Bool(same))
    });
}

fn no_memory(rt: &mut Runtime) -> Throw {
    Throw::Value(rt.new_error("RangeError", "Array buffer allocation failed"))
}

/// What takes long on purpose.
fn define_keys(define: &mut Define<'_>) {
    // `(hash, password, salt, rounds, size)`
    define.add_long("pbkdf2", |rt, _, args| {
        let (password, salt) = (secret(rt, args, 1)?, bytes(rt, args, 2)?);
        let (rounds, size) = (small(args, 3), size(args, 4));
        let weight = size.saturating_add(password.len() + salt.len());
        let hash = hash_of(rt, args, 0);
        heavy(
            weight,
            hash.map(|hash| move || hash.pbkdf2(&password, &salt, rounds, size)),
        )
    });
    // `(hash, key, salt, info, size)`
    define.add_long("hkdf", |rt, _, args| {
        let (key, salt) = (secret(rt, args, 1)?, bytes(rt, args, 2)?);
        let (info, size) = (bytes(rt, args, 3)?, size(args, 4));
        let weight = size.saturating_add(key.len() + salt.len() + info.len());
        let hash = hash_of(rt, args, 0);
        heavy(
            weight,
            hash.map(|hash| move || hash.hkdf(&key, &salt, &info, size)),
        )
    });
    // `(password, salt, size, N, r, p)`
    define.add_long("scrypt", |rt, _, args| {
        let (password, salt) = (secret(rt, args, 0)?, bytes(rt, args, 1)?);
        let (size, cost) = (size(args, 2), scrypt_cost(args, 3));
        let memory = usize::try_from(cost.memory()).unwrap_or(usize::MAX);
        let weight = memory.saturating_add(size);
        let weight = weight.saturating_add(password.len() + salt.len());
        heavy(weight, Some(move || cost.derive(&password, &salt, size)))
    });
    // `(N, r, p, most bytes)`: 1 when they are no cost, 2 when it takes more memory, else 0.
    define.now("checkScrypt", |_, _, args| {
        let cost = scrypt_cost(args, 0);
        Ok(Value::Number(if !cost.is_valid() {
            1.0
        } else if cost.memory() > u128::from(whole(args, 3)) {
            2.0
        } else {
            0.0
        }))
    });
}

fn scrypt_cost(args: &[Value], at: usize) -> ScryptCost {
    ScryptCost {
        cost: whole(args, at),
        block_size: small(args, at + 1),
        parallel: small(args, at + 2),
    }
}

fn define_random(define: &mut Define<'_>) {
    // `(bytes, from, size)`: fills that part of them.
    define.now("random", |rt, state, args| {
        let (from, size) = (size(args, 1), size(args, 2));
        if size == 0 {
            return Ok(Value::Undefined);
        }
        let part = from..from.saturating_add(size);
        let filled = rt.change_bytes_of(&given(args, 0), part, |part| {
            state.machine.fill_random(part)
        });
        // Nothing may go on with bytes that are not random.
        let Some(filled) = filled else {
            return Err(Unreachable::thrown(rt));
        };
        if let Err(error) = filled {
            let message = format!("The system has no random bytes: {error}");
            return Err(Throw::Value(rt.new_error("Error", &message)));
        }
        Ok(Value::Undefined)
    });
}

#[cfg(test)]
mod tests {
    use bmux_js::value::Throw;
    use bmux_js::{Runtime, Value};

    use super::functions;
    use crate::{Host, HostOptions, NativeSystem, on_script_thread};

    fn call(rt: &mut Runtime, host: &Value, name: &str, args: &[Value]) -> Result<Value, String> {
        let key = rt.key(name);
        let function = rt.get_v(host, key).unwrap_or_default();
        rt.call(&function, &Value::Undefined, args)
            .map_err(|error| match error {
                Throw::Value(error) => {
                    let key = rt.key("message");
                    let message = rt.get_v(&error, key).unwrap_or_default();
                    match message {
                        Value::String(text) => rt.string_text(text),
                        _ => String::new(),
                    }
                }
                Throw::Terminate(_) => "the end".to_string(),
            })
    }

    /// The result, or the message of the error.
    fn told(rt: &mut Runtime, host: &Value, name: &str, args: &[Value]) -> String {
        match call(rt, host, name, args) {
            Ok(Value::Undefined) => "undefined".to_string(),
            Ok(Value::Bool(value)) => value.to_string(),
            Ok(_) => "something".to_string(),
            Err(message) => message,
        }
    }

    /// `crypto.js` never asks for that. If it did, zeros would pass for random bytes, anything
    /// for equal, and any key for the empty one.
    #[test]
    #[allow(clippy::too_many_lines)] // One list of values for all.
    fn what_has_no_bytes_here_is_refused() {
        on_script_thread(|| {
            let system = std::rc::Rc::new(NativeSystem::new());
            let mut host = Host::new(system, &HostOptions::default());
            let (rt, state) = (&mut host.rt, &host.state);
            let roots = rt.root_table();
            let natives = roots.root(functions(rt, state));
            let natives = natives.value();
            let made = rt.eval_script(
                "const cut = new ArrayBuffer(8, { maxByteLength: 8 });
                 const lost = [new Uint8Array(cut, 4, 4), new DataView(cut, 4, 4)];
                 cut.resize(2);
                 [{}, [1], new Uint8Array(4), new SharedArrayBuffer(4), new Uint8Array(new SharedArrayBuffer(4)), ...lost]",
                "test",
            );
            let values = roots.root(made.unwrap_or_default());
            let at = |rt: &mut Runtime, index: usize| {
                let key = rt.key(&index.to_string());
                rt.get_v(&values.value(), key).unwrap_or_default()
            };
            let [plain, array, four, shared, view, lost, lost_view] =
                std::array::from_fn(|index| at(rt, index));
            let md5 = rt.string_value("md5");
            let md5 = roots.root(md5);
            let zero = Value::from(0_u32);
            let some = Value::from(4_u32);
            let refused = "The bytes of a value cannot be reached";
            for wrong in [&plain, &array, &Value::Undefined, &Value::Null, &some] {
                let mut ask = |name, args: &[Value]| {
                    assert_eq!(told(rt, &natives, name, args), refused, "{name} {wrong:?}");
                };
                let wrong = || wrong.clone();
                let (hash, one) = (|| md5.value(), || Value::from(1_u32));
                ask("random", &[wrong(), zero.clone(), some.clone()]);
                ask("equal", &[wrong(), wrong()]);
                ask("equal", &[four.clone(), wrong()]);
                ask("equal", &[wrong(), four.clone()]);
                ask(
                    "pbkdf2",
                    &[hash(), wrong(), four.clone(), one(), some.clone()],
                );
                ask(
                    "pbkdf2",
                    &[hash(), four.clone(), wrong(), one(), some.clone()],
                );
                ask(
                    "hkdf",
                    &[hash(), wrong(), four.clone(), four.clone(), one()],
                );
                ask(
                    "hkdf",
                    &[hash(), four.clone(), four.clone(), wrong(), one()],
                );
                let cost = Value::from(2_u32);
                ask(
                    "scrypt",
                    &[wrong(), four.clone(), one(), cost, one(), one()],
                );
                if !matches!(wrong(), Value::Undefined) {
                    ask("start", &[hash(), wrong()]);
                }
            }
            let hash = call(rt, &natives, "start", &[md5.value()]).unwrap_or_default();
            let hash = roots.root(hash);
            assert_eq!(
                told(rt, &natives, "update", &[hash.value(), plain]),
                refused
            );
            // More than there are.
            let args = [four.clone(), zero.clone(), Value::from(5_u32)];
            assert_eq!(told(rt, &natives, "random", &args), refused);
            assert_eq!(
                told(
                    rt,
                    &natives,
                    "random",
                    &[lost.clone(), zero.clone(), some.clone()]
                ),
                refused
            );
            // Views that lost their buffer have a length of 0 for scripts, so they are empty.
            for lost in [lost, lost_view] {
                assert_eq!(
                    told(rt, &natives, "update", &[hash.value(), lost.clone()]),
                    "undefined"
                );
                assert_eq!(
                    told(rt, &natives, "equal", &[lost.clone(), four.clone()]),
                    "false"
                );
                assert_eq!(
                    told(rt, &natives, "random", &[lost, zero.clone(), zero.clone()]),
                    "undefined"
                );
            }
            // Shared memory is reached like any other.
            for shared in [shared, view] {
                let args = [shared.clone(), four.clone()];
                assert_eq!(told(rt, &natives, "equal", &args), "true");
                let fill = [shared, zero.clone(), some.clone()];
                // Four zeros by chance, twice: once in 2 ** 64 runs.
                let filled = (0..2).any(|_| {
                    assert_eq!(told(rt, &natives, "random", &fill), "undefined");
                    told(rt, &natives, "equal", &args) == "false"
                });
                assert!(filled);
            }
        });
    }
}
