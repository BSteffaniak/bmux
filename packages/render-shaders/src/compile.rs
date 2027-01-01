//! What a pass becomes, and what it is made from. `translate` does it, where it is built in.

use crate::facts::Facts;
use crate::{Input, Language, Parameter, ParameterValues, Warp, wgsl};

/// Bindings of group 0. Each input takes two from [`BINDING_FIRST_INPUT`] on: its texture and
/// its sampler.
pub const BINDING_FRAME: u32 = 0;
pub const BINDING_THEME: u32 = 1;
pub const BINDING_PARAMETERS: u32 = 2;
pub const BINDING_FIRST_INPUT: u32 = 3;

/// A GLSL pass always has this many inputs; the ones it does not name are transparent.
pub const GLSL_CHANNELS: usize = 4;

/// The vertex stage of every pass: one triangle over the whole target, for `draw(0..3, 0..1)`.
pub const VERTEX_WGSL: &str = "\
@vertex fn fx_vertex(@builtin(vertex_index) index: u32) -> @builtin(position) vec4<f32> {
    let corner = vec2<f32>(f32((index << 1u) & 2u), f32(index & 2u));
    return vec4<f32>(corner * 2.0 - 1.0, 0.0, 1.0);
}
";
pub const VERTEX_ENTRY: &str = "fx_vertex";

/// A pass ready for a GPU.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompiledPass {
    /// The whole fragment module.
    pub wgsl: String,
    pub entry: &'static str,
    /// Inputs the module declares: at least [`GLSL_CHANNELS`] for GLSL.
    pub bound_inputs: usize,
    pub facts: Facts,
}

impl CompiledPass {
    /// The module with `values` in it instead of what is bound: faster to run, but only for
    /// them. `None` for a shader written in GLSL.
    #[must_use]
    pub fn wgsl_with(&self, values: &ParameterValues) -> Option<String> {
        wgsl::with_values(&self.wgsl, values)
    }
}

/// One source to compile, with what its manifest says about it.
#[cfg_attr(
    not(feature = "translate"),
    expect(dead_code, reason = "what translates it is not built")
)]
#[derive(Clone, Copy)]
pub struct Job<'a> {
    pub file: &'a str,
    pub source: &'a str,
    pub language: Language,
    pub inputs: &'a [Input],
    /// Whether inputs have names of their own in GLSL.
    pub named: bool,
    pub parameters: &'a [Parameter],
    pub warp: &'a Warp,
}
