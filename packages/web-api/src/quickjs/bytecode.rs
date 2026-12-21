//! Classic scripts compiled once per process and reused as bytecode
//! (through [`crate::code_cache`]).

use std::ffi::CString;
use std::sync::OnceLock;

use rquickjs::{Ctx, Value, qjs};

use crate::code_cache::{CodeCache, MIN_CACHED_SOURCE};

fn cache() -> &'static CodeCache {
    static CACHE: OnceLock<CodeCache> = OnceLock::new();
    CACHE.get_or_init(CodeCache::default)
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
        && let Some(bytecode) = cache().lookup(source)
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
            cache().store(source, bytes);
        }
    }
    // SAFETY: `function` is owned by us and consumed by `JS_EvalFunction`.
    let result = unsafe { qjs::JS_EvalFunction(raw, function) };
    checked(ctx, result)
}
