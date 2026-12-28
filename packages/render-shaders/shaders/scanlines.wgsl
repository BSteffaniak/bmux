//! [shader]
//! name = "scanlines"
//! version = "1"
//! description = "Plain scanlines, without the rest of a picture tube"
//! author = "bmux"
//! license = "MPL-2.0"
//!
//! [[parameter]]
//! name = "strength"
//! type = "float"
//! default = 0.25
//!
//! [[parameter]]
//! name = "line_height"
//! unit = "px"
//! type = "float"
//! min = 2.0
//! max = 12.0
//! step = 0.5
//! default = 3.0
//!
//! [[pass]]
//! source = "scanlines.wgsl"
//! reach = 0

fn effect(pixel: FxPixel) -> vec4<f32> {
    let color = textureSampleLevel(composition, composition_sampler, pixel.uv, 0.0);
    let height = max(params.line_height * frame.scale_factor, 2.0);
    let place = fract((pixel.position.y + frame.target_origin.y) / height) - 0.5;
    let light = fx_to_linear(color.rgb);
    let width = mix(0.25, 0.5, clamp(fx_luma(light), 0.0, 1.0));
    let line = exp(-place * place / (2.0 * width * width));
    let drawn = light * mix(1.0, line, params.strength) * (1.0 + 0.3 * params.strength);
    return vec4<f32>(fx_to_srgb(clamp(drawn, vec3<f32>(0.0), vec3<f32>(1.0))), color.a);
}
