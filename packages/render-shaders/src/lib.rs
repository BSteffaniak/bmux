//! Shader packages for terminal windows. See the README for the format and for what belongs here.

#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

mod animation;
pub mod builtin;
mod catalog;
mod compile;
mod diagnostic;
mod facts;
#[cfg(feature = "translate")]
mod glsl;
mod limits;
mod manifest;
mod package;
mod parameter;
mod stack;
#[cfg(feature = "translate")]
mod translate;
mod uniforms;
#[cfg(feature = "translate")]
mod walk;
mod warp;
#[cfg_attr(
    not(feature = "translate"),
    expect(dead_code, reason = "what translates it is not built")
)]
mod wgsl;

pub use animation::{Animation, AnimationMode, AnimationOverride, MAX_FLICKER_HZ, PowerState};
pub use catalog::{Catalog, Located, ReadInstalled, Source};
pub use compile::{
    BINDING_FIRST_INPUT, BINDING_FRAME, BINDING_PARAMETERS, BINDING_THEME, CompiledPass,
    GLSL_CHANNELS, VERTEX_ENTRY, VERTEX_WGSL,
};
pub use diagnostic::{Diagnostic, Severity, ShaderError};
pub use facts::Facts;
pub use limits::Limits;
pub use manifest::{
    Address, Asset, AssetContent, Condition, Duration, Feedback, Filter, Input, InputSource, Layer,
    Manifest, Output, Pass, Size, TargetKind, TextureFormat,
};
pub use package::{Files, Language, Origin, ShaderPackage, file_name_is_shader};
pub use parameter::{Parameter, ParameterKind, ParameterValues, RawValue, Value};
pub use stack::{Preset, StackEntry, TargetSelector};
pub use uniforms::{FrameUniforms, ThemeUniforms, UniformBlock, UniformField};
pub use warp::{BoundWarp, Warp, WarpKind, WarpScalar};
