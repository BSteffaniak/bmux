//! [shader]
//! name = "vignette"
//! version = "1"
//! description = "Darkens the corners"
//! author = "bmux"
//! license = "MPL-2.0"
//!
//! [[parameter]]
//! name = "strength"
//! type = "float"
//! default = 0.4
//!
//! [[parameter]]
//! name = "size"
//! about = "How far from the corners it starts to darken"
//! type = "float"
//! min = 0.1
//! default = 0.5
//!
//! [[parameter]]
//! name = "color"
//! type = "color"
//! default = "#000000"
//!
//! [[pass]]
//! source = "vignette.wgsl"
//! reach = 0

fn effect(pixel: FxPixel) -> vec4<f32> {
    let color = textureSampleLevel(composition, composition_sampler, pixel.uv, 0.0);
    let corners = pixel.uv * (1.0 - pixel.uv);
    let light = pow(clamp(corners.x * corners.y * 16.0, 0.0, 1.0), params.size);
    return vec4<f32>(mix(color.rgb, params.color.rgb, (1.0 - light) * params.strength), color.a);
}
