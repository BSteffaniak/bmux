//! [shader]
//! name = "dusk"
//! version = "1"
//! description = "Evening light: warm highlights, blue shadows and a glow from below"
//! author = "bmux"
//! license = "MPL-2.0"
//!
//! [[parameter]]
//! name = "strength"
//! type = "float"
//! min = 0.0
//! max = 1.0
//! default = 0.35
//!
//! [[parameter]]
//! name = "light"
//! about = "The colour of the sun"
//! type = "color"
//! default = "#ffb070"
//!
//! [[parameter]]
//! name = "shade"
//! about = "The colour of the shadows"
//! type = "color"
//! default = "#304878"
//!
//! [[pass]]
//! source = "dusk.wgsl"
//! reach = 0

fn effect(pixel: FxPixel) -> vec4<f32> {
    let color = textureSampleLevel(composition, composition_sampler, pixel.uv, 0.0);
    let bright = dot(color.rgb, vec3<f32>(0.2126, 0.7152, 0.0722));
    // As strong in the middle tones as at both ends, so text keeps its contrast.
    let graded = color.rgb * mix(params.shade.rgb + 0.6, params.light.rgb + 0.15, bright);
    let horizon = smoothstep(0.4, 1.0, pixel.uv.y) * 0.12;
    let lit = graded + params.light.rgb * horizon * color.a;
    return vec4<f32>(mix(color.rgb, min(lit, vec3<f32>(color.a)), params.strength), color.a);
}
