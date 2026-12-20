//! Classic scripts compiled once per process and reused as bytecode.
//!
//! Large libraries take seconds to compile (Mermaid's bundle takes about
//! 3.6 s); pages that load the same bundle again evaluate cached bytecode
//! instead. Entries are keyed by the exact source text (a hash finds the
//! entry; the stored source confirms it), so a cache hit always runs the
//! bytecode of identical source. The cache holds at most
//! [`MAX_CACHE_BYTES`] of bytecode and evicts the least recently used.

use std::collections::BTreeMap;
use std::ffi::CString;
use std::hash::{Hash, Hasher};
use std::sync::{Arc, Mutex, PoisonError};

use rquickjs::{Ctx, Value, qjs};

/// Sources shorter than this are compiled every time.
pub const MIN_CACHED_SOURCE: usize = 16 * 1024;
/// The most bytecode, in bytes, the cache keeps.
pub const MAX_CACHE_BYTES: usize = 192 * 1024 * 1024;

struct Entry {
    source: Arc<str>,
    bytecode: Arc<[u8]>,
    used: u64,
}

#[derive(Default)]
struct Cache {
    entries: BTreeMap<(u64, usize), Entry>,
    bytes: usize,
    clock: u64,
}

fn cache() -> &'static Mutex<Cache> {
    static CACHE: std::sync::OnceLock<Mutex<Cache>> = std::sync::OnceLock::new();
    CACHE.get_or_init(Mutex::default)
}

fn key(source: &str) -> (u64, usize) {
    let mut hasher = std::hash::DefaultHasher::new();
    source.hash(&mut hasher);
    (hasher.finish(), source.len())
}

fn lookup(source: &str) -> Option<Arc<[u8]>> {
    let mut cache = cache().lock().unwrap_or_else(PoisonError::into_inner);
    cache.clock += 1;
    let clock = cache.clock;
    let entry = cache.entries.get_mut(&key(source))?;
    if &*entry.source != source {
        return None;
    }
    entry.used = clock;
    let bytecode = Arc::clone(&entry.bytecode);
    drop(cache);
    Some(bytecode)
}

fn store(source: &str, bytecode: Vec<u8>) {
    if bytecode.len() > MAX_CACHE_BYTES {
        return;
    }
    let mut cache = cache().lock().unwrap_or_else(PoisonError::into_inner);
    cache.clock += 1;
    let clock = cache.clock;
    while cache.bytes + bytecode.len() > MAX_CACHE_BYTES {
        let Some(oldest) = cache
            .entries
            .iter()
            .min_by_key(|(_, entry)| entry.used)
            .map(|(key, _)| *key)
        else {
            break;
        };
        if let Some(entry) = cache.entries.remove(&oldest) {
            cache.bytes -= entry.bytecode.len();
        }
    }
    cache.bytes += bytecode.len();
    let old = cache.entries.insert(
        key(source),
        Entry {
            source: source.into(),
            bytecode: bytecode.into(),
            used: clock,
        },
    );
    if let Some(old) = old {
        cache.bytes -= old.bytecode.len();
    }
}

fn checked<'js>(ctx: &Ctx<'js>, value: qjs::JSValue) -> rquickjs::Result<Value<'js>> {
    // SAFETY: `value` was just returned by the engine for this context and is
    // owned by us; `Value::from_raw` takes over that reference.
    if unsafe { qjs::JS_IsException(value) } {
        return Err(rquickjs::Error::Exception);
    }
    Ok(unsafe { Value::from_raw(ctx.clone(), value) })
}

/// Evaluate a classic script in the global scope, reusing (or filling) the
/// bytecode cache for large sources.
///
/// # Errors
///
/// * The script fails to compile or throws (`rquickjs::Error::Exception`;
///   the exception is pending on `ctx`).
pub fn eval<'js>(ctx: &Ctx<'js>, source: &str, name: &str) -> rquickjs::Result<Value<'js>> {
    let raw = ctx.as_raw().as_ptr();
    if source.len() >= MIN_CACHED_SOURCE
        && let Some(bytecode) = lookup(source)
    {
        // SAFETY: the bytes were written by `JS_WriteObject` in this process
        // from a function compiled by the same engine build, which is the
        // input `JS_ReadObject` requires. The returned function object is
        // consumed by `JS_EvalFunction`.
        let function = unsafe {
            qjs::JS_ReadObject(
                raw,
                bytecode.as_ptr(),
                bytecode.len() as qjs::size_t,
                qjs::JS_READ_OBJ_BYTECODE.cast_signed(),
            )
        };
        // SAFETY: as above; an exception value is never passed on.
        if unsafe { qjs::JS_IsException(function) } {
            return Err(rquickjs::Error::Exception);
        }
        let result = unsafe { qjs::JS_EvalFunction(raw, function) };
        return checked(ctx, result);
    }
    let mut input = source.as_bytes().to_vec();
    let len = input.len();
    // The engine requires a terminating NUL after the input.
    input.push(0);
    let file = CString::new(name.replace('\0', "")).unwrap_or_default();
    let flags = qjs::JS_EVAL_TYPE_GLOBAL | qjs::JS_EVAL_FLAG_COMPILE_ONLY;
    // SAFETY: `input` is NUL-terminated with `len` bytes before the NUL, and
    // `file` is a valid C string; both outlive the call.
    let function = unsafe {
        qjs::JS_Eval(
            raw,
            input.as_ptr().cast(),
            len as qjs::size_t,
            file.as_ptr(),
            flags.cast_signed(),
        )
    };
    // SAFETY: an exception value is never passed on.
    if unsafe { qjs::JS_IsException(function) } {
        return Err(rquickjs::Error::Exception);
    }
    if len >= MIN_CACHED_SOURCE {
        let mut size: qjs::size_t = 0;
        // SAFETY: `function` is a live bytecode function of this context;
        // the returned buffer is allocated by the engine and freed below.
        let buffer = unsafe {
            qjs::JS_WriteObject(
                raw,
                &raw mut size,
                function,
                qjs::JS_WRITE_OBJ_BYTECODE.cast_signed(),
            )
        };
        if buffer.is_null() {
            // Serialization failure only loses caching; clear its exception.
            let _ = ctx.catch();
        } else {
            // SAFETY: the engine wrote `size` bytes at `buffer`.
            let bytes =
                unsafe { std::slice::from_raw_parts(buffer, usize::try_from(size).unwrap_or(0)) }
                    .to_vec();
            // SAFETY: `buffer` came from the engine's allocator for this context.
            unsafe { qjs::js_free(raw, buffer.cast()) };
            store(source, bytes);
        }
    }
    // SAFETY: `function` is owned by us and consumed by `JS_EvalFunction`.
    let result = unsafe { qjs::JS_EvalFunction(raw, function) };
    checked(ctx, result)
}
