//! What a renderer runs on, and why: GPU adapter choice, CPU threads, SIMD level.
//!
//! Pure data and pure functions. Nothing here links a GPU API, reads a file or starts
//! anything, so configuration, the CLI and tests use it on machines without a GPU. The
//! `bmux_gpu` crate enumerates real adapters and picks one through [`choose`], the same
//! function [`resolve`] explains choices with.

#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

mod adapter;
mod environment;
mod probe;
mod resolve;
mod settings;

pub use adapter::{
    AdapterInfo, AdapterKind, AdapterRequest, AdapterSelector, Choice, GpuClass, GraphicsApi,
    NoAdapter, Vendor, choose,
};
pub use environment::{
    ENVIRONMENT_VARIABLES, EnvironmentVariable, SIMD_VALUES, environment_layers, process_simd,
};
pub use probe::ProbeLine;
pub use resolve::{
    Consumer, CpuPath, Decided, GpuAdapters, GpuPath, Machine, Resolution, Support, Target,
    gpu_request, resolve, simd_level,
};
pub use settings::{Backend, InvalidSetting, Layer, Power, Setting, Settings};
