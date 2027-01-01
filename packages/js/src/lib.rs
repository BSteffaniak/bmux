//! An owned ECMAScript engine.
#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

pub mod arena;
pub mod ast;
pub mod atoms;
pub mod bigint;
pub(crate) mod builtins;
pub mod bytecode;
pub mod code_cache;
pub mod compiler;
pub mod coverage;
pub mod float16;
pub mod heap;
pub mod host;
pub mod inspect;
pub mod intl;
pub mod lexer;
pub mod math;
pub mod module;
pub mod number;
pub mod object;
pub mod parser;
pub mod probe;
pub mod regexp;
pub mod runtime;
pub mod shape;
pub mod shared;
pub mod stack;
pub mod string;
pub mod unicode;
pub mod value;
pub mod wire;

pub use runtime::diagnostics::SourcePlace;
pub use runtime::list::{ListClock, NewList};
pub use runtime::{
    CompileHook, CompileKind, CompileRequest, CompiledScript, DynamicKind, GivenModule, GivenState,
    ImportHook, ImportMetaHook, InputValue, JsError, ModuleCodeCache, Persistent, Realm,
    RealmImage, Request as ModuleRequest, Runtime, RuntimeOptions,
};
pub use string::{ConstStr, JsBigInt, JsStr};
pub use unicode::UNICODE_VERSION;
pub use value::{Gc, JsResult, Throw, Value};
