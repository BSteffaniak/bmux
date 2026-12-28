//! [shader]
//! name = "chromatic"
//! version = "1"
//! description = "Red and blue drift apart towards the edges, as in a simple lens"
//! author = "bmux"
//! license = "MPL-2.0"
//!
//! [[parameter]]
//! name = "amount"
//! unit = "px"
//! type = "float"
//! max = 12.0
//! default = 2.0
//!
//! [[parameter]]
//! name = "everywhere"
//! about = "The same shift all over instead of only at the edges"
//! type = "bool"
//! default = false
//!
//! [[pass]]
//! source = "chromatic.wgsl"
//! # The largest amount, at a scale factor of up to 3.
//! reach = 37

fn effect(pixel: FxPixel) -> vec4<f32> {
    let from_middle = pixel.uv * 2.0 - 1.0;
    let lens = from_middle * dot(from_middle, from_middle) * 0.5;
    let shift = select(lens, vec2<f32>(1.0, 0.0), params.everywhere != 0)
        * params.amount * min(frame.scale_factor, 3.0) / frame.target_size;
    let red = textureSampleLevel(composition, composition_sampler, pixel.uv + shift, 0.0).r;
    let middle = textureSampleLevel(composition, composition_sampler, pixel.uv, 0.0);
    let blue = textureSampleLevel(composition, composition_sampler, pixel.uv - shift, 0.0).b;
    return vec4<f32>(red, middle.g, blue, middle.a);
}
