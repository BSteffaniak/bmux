//! [shader]
//! name = "film-grain"
//! version = "1"
//! description = "Fine moving grain"
//! author = "bmux"
//! license = "MPL-2.0"
//!
//! [animation]
//! mode = "animated"
//! fps = 24
//! settle_after_idle_ms = 60000
//!
//! [[parameter]]
//! name = "strength"
//! type = "float"
//! max = 0.5
//! default = 0.08
//!
//! [[parameter]]
//! name = "size"
//! unit = "px"
//! type = "float"
//! min = 1.0
//! max = 4.0
//! default = 1.0
//!
//! [[asset]]
//! name = "grain"
//! noise = 256
//! seed = 2
//!
//! [[pass]]
//! source = "film-grain.wgsl"
//! inputs = ["composition", { from = "grain", address = "repeat", filter = "nearest" }]
//! reach = 0

fn effect(pixel: FxPixel) -> vec4<f32> {
    let color = textureSampleLevel(composition, composition_sampler, pixel.uv, 0.0);
    let bits = fx_random(u32(max(frame.frame, 0)));
    let shift = vec2<f32>(f32(bits & 255u), f32((bits >> 8u) & 255u));
    let place = floor(pixel.position / (params.size * frame.scale_factor)) + shift;
    let grit = textureSampleLevel(grain, grain_sampler, (place + 0.5) / 256.0, 0.0).r - 0.5;
    // Most in the middle tones, as on film; black text on white stays clean.
    let tone = fx_luma(color.rgb);
    let amount = params.strength * (0.35 + 2.6 * tone * (1.0 - tone));
    return vec4<f32>(clamp(color.rgb + grit * amount, vec3<f32>(0.0), vec3<f32>(1.0)), color.a);
}
