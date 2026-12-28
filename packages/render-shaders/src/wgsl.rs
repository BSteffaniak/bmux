//! Shaders in WGSL: the author writes `fn effect(pixel: FxPixel) -> vec4<f32>`, and everything
//! it can use follows the source.

use std::fmt::Write as _;

use crate::compile::{BINDING_FIRST_INPUT, BINDING_FRAME, BINDING_PARAMETERS, BINDING_THEME};
use crate::parameter::wgsl_struct;
use crate::{FrameUniforms, Input, Parameter, ThemeUniforms, UniformBlock as _, Warp};

const LIBRARY: &str = include_str!("library.wgsl");

/// Names the generated text takes; an input cannot have them.
pub const RESERVED: [&str; 4] = ["frame", "theme", "params", "effect"];

/// `source` with what it can use after it.
pub fn assemble(source: &str, inputs: &[Input], parameters: &[Parameter], warp: &Warp) -> String {
    let mut text = String::with_capacity(source.len() + LIBRARY.len() + 8192);
    text.push_str(source);
    text.push('\n');
    text.push_str(&FrameUniforms::wgsl_struct("FxFrame"));
    text.push_str(&ThemeUniforms::wgsl_struct("FxTheme"));
    text.push_str(&wgsl_struct("FxParams", parameters));
    for (binding, name, kind) in [
        (BINDING_FRAME, "frame", "FxFrame"),
        (BINDING_THEME, "theme", "FxTheme"),
        (BINDING_PARAMETERS, "params", "FxParams"),
    ] {
        let _ = writeln!(
            text,
            "@group(0) @binding({binding}) var<uniform> {name}: {kind};"
        );
    }
    for (input, texture) in inputs.iter().zip((BINDING_FIRST_INPUT..).step_by(2)) {
        let name = &input.name;
        let _ = writeln!(
            text,
            "@group(0) @binding({texture}) var {name}: texture_2d<f32>;\n\
             @group(0) @binding({}) var {name}_sampler: sampler;",
            texture + 1
        );
    }
    text.push_str(LIBRARY);
    text.push_str(&warp.wgsl());
    text.push_str(
        "@fragment fn fx_fragment(@builtin(position) position: vec4<f32>) -> @location(0) vec4<f32> {\n    \
         let size = frame.resolution.xy;\n    \
         return effect(FxPixel(position.xy / size, position.xy, size));\n}\n",
    );
    text
}
