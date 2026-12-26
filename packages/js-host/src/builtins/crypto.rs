//! The functions of the host under Node's `crypto`: hashes, keys made of passwords, random bytes.
//! `crypto.js` checks what scripts give; what is wrong here all the same is an answer, not a
//! panic.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::io;
use std::rc::Rc;

use bmux_js::value::Throw;
use bmux_js::{JsResult, Runtime, Value};
use bmux_wipe::WipeOnDrop;
use subtle::ConstantTimeEq as _;

use super::files::Define;
use crate::digests::{Hash, NAMES, Running, ScryptCost};
use crate::host::State;
use crate::machine::tasks::Task;

/// The class of the objects of hashes under way.
const CLASS: u32 = 1;

/// Hashes under way, for as long as a script has their object.
#[derive(Default)]
struct Hashes {
    all: BTreeMap<u64, Running>,
    next: u64,
}

impl Hashes {
    fn add(this: &RefCell<Self>, rt: &mut Runtime, hash: Running) -> Value {
        let mut hashes = this.borrow_mut();
        for gone in rt.take_freed_host_keys() {
            hashes.all.remove(&gone);
        }
        hashes.next += 1;
        let id = hashes.next;
        hashes.all.insert(id, hash);
        let object = rt.new_host_object(None, CLASS, id);
        rt.set_host_wrapper(id, &object);
        object
    }
}

fn id_of(rt: &Runtime, args: &[Value]) -> Option<u64> {
    let (class, id) = rt.host_object(args.first()?)?;
    (class == CLASS).then_some(id)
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

fn size(args: &[Value], at: usize) -> usize {
    usize::try_from(whole(args, at)).unwrap_or(usize::MAX)
}

/// The bytes of a view or buffer, or of text as UTF-8.
fn bytes(rt: &Runtime, args: &[Value], at: usize) -> Vec<u8> {
    match args.get(at) {
        Some(Value::String(text)) => rt.string_text(*text).into_bytes(),
        Some(value) => rt.view_bytes(value).unwrap_or_default(),
        None => Vec::new(),
    }
}

fn hash_of(rt: &Runtime, args: &[Value], at: usize) -> Option<Hash> {
    match args.get(at) {
        Some(Value::String(name)) => Hash::of(&rt.string_text(*name)),
        _ => None,
    }
}

/// Bytes nobody may find in memory later.
type Secret = WipeOnDrop<Vec<u8>>;

fn secret(rt: &Runtime, args: &[Value], at: usize) -> Secret {
    WipeOnDrop::new(bytes(rt, args, at))
}

/// Makes a value of a key.
type Give = fn(&mut Runtime, &State, Secret) -> JsResult<Value>;

/// Work on another thread that makes a key, and that it takes `weight` bytes.
fn heavy(
    weight: usize,
    make: Option<impl FnOnce() -> io::Result<Vec<u8>> + Send + 'static>,
) -> (usize, Task<Secret>, Give) {
    let task = make.map_or_else(
        || Task::ready(Err(io::ErrorKind::InvalidInput.into())),
        |make| Task::computing(move || make().map(WipeOnDrop::new)),
    );
    (weight.max(1), task, |rt, _, key| rt.new_uint8_array(&key))
}

/// The object with the functions.
pub fn functions(rt: &mut Runtime, state: &Rc<State>) -> Value {
    Define::object(rt, state, |define| {
        define_hashes(define);
        define_keys(define);
        define_random(define);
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
    let hashes = Rc::<RefCell<Hashes>>::default();
    let all = Rc::clone(&hashes);
    define.now("start", move |rt, _, args| {
        let hash = hash_of(rt, args, 0).and_then(|hash| match args.get(1) {
            None | Some(Value::Undefined) => Some(hash.start()),
            Some(_) => hash.keyed(&secret(rt, args, 1)),
        });
        Ok(hash.map_or(Value::Undefined, |hash| Hashes::add(&all, rt, hash)))
    });
    // `(hash, text or bytes)`
    let all = Rc::clone(&hashes);
    define.now("update", move |rt, _, args| {
        let mut hashes = all.borrow_mut();
        if let Some(hash) = id_of(rt, args).and_then(|id| hashes.all.get_mut(&id)) {
            match args.get(1) {
                Some(Value::String(text)) => hash.update(rt.string_text(*text).as_bytes()),
                Some(value) => hash.update(rt.bytes_of(value).unwrap_or_default()),
                None => {}
            }
        }
        Ok(Value::Undefined)
    });
    let all = Rc::clone(&hashes);
    define.now("copy", move |rt, _, args| {
        let copy = id_of(rt, args).and_then(|id| all.borrow().all.get(&id)?.copy());
        Ok(copy.map_or(Value::Undefined, |hash| Hashes::add(&all, rt, hash)))
    });
    // `(hash, size)`: its bytes. It is over then.
    define.now("finish", move |rt, _, args| {
        let hash = id_of(rt, args).and_then(|id| hashes.borrow_mut().all.remove(&id));
        let bytes = hash.map(|hash| hash.finish(size(args, 1)));
        match bytes.transpose() {
            Ok(bytes) => rt.new_uint8_array(&bytes.unwrap_or_default()),
            Err(_) => Err(no_memory(rt)),
        }
    });
    // Of bytes with the same length.
    define.now("equal", |rt, _, args| {
        let [a, b] = [0, 1].map(|at| args.get(at).and_then(|value| rt.bytes_of(value)));
        let same = a.unwrap_or_default().ct_eq(b.unwrap_or_default());
        Ok(Value::Bool(same.into()))
    });
}

fn no_memory(rt: &mut Runtime) -> Throw {
    Throw::Value(rt.new_error("RangeError", "Array buffer allocation failed"))
}

/// What takes long on purpose.
fn define_keys(define: &mut Define<'_>) {
    // `(hash, password, salt, rounds, size)`
    define.add_long("pbkdf2", |rt, args| {
        let (password, salt) = (secret(rt, args, 1), bytes(rt, args, 2));
        let (rounds, size) = (small(args, 3), size(args, 4));
        let weight = size.saturating_add(password.len() + salt.len());
        let hash = hash_of(rt, args, 0);
        heavy(
            weight,
            hash.map(|hash| move || hash.pbkdf2(&password, &salt, rounds, size)),
        )
    });
    // `(hash, key, salt, info, size)`
    define.add_long("hkdf", |rt, args| {
        let (key, salt) = (secret(rt, args, 1), bytes(rt, args, 2));
        let (info, size) = (bytes(rt, args, 3), size(args, 4));
        let weight = size.saturating_add(key.len() + salt.len() + info.len());
        let hash = hash_of(rt, args, 0);
        heavy(
            weight,
            hash.map(|hash| move || hash.hkdf(&key, &salt, &info, size)),
        )
    });
    // `(password, salt, size, N, r, p)`
    define.add_long("scrypt", |rt, args| {
        let (password, salt) = (secret(rt, args, 0), bytes(rt, args, 1));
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
        let all = args.first().and_then(|into| rt.bytes_of_mut(into));
        let part = all.and_then(|all| all.get_mut(from..from.checked_add(size)?));
        if let Some(Err(error)) = part.map(|part| state.machine.fill_random(part)) {
            // Nothing may go on with bytes that are not random.
            let message = format!("The system has no random bytes: {error}");
            return Err(Throw::Value(rt.new_error("Error", &message)));
        }
        Ok(Value::Undefined)
    });
}
