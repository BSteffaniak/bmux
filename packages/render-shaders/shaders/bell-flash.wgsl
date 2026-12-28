//! [shader]
//! name = "bell-flash"
//! version = "1"
//! description = "The bell as a short glow along the edges"
//! author = "bmux"
//! license = "MPL-2.0"
//!
//! [animation]
//! mode = "on-change"
//! fps = 0
//! settle_ms = 600
//!
//! [[parameter]]
//! name = "color"
//! type = "color"
//! default = "#ffcc33"
//!
//! [[parameter]]
//! name = "strength"
//! type = "float"
//! default = 0.6
//!
//! [[parameter]]
//! name = "width"
//! about = "How far the glow reaches inwards"
//! unit = "px"
//! type = "float"
//! min = 4.0
//! max = 400.0
//! step = 1.0
//! default = 48.0
//!
//! [[parameter]]
//! name = "duration"
//! unit = "ms"
//! type = "float"
//! min = 100.0
//! max = 600.0
//! step = 10.0
//! default = 450.0
//!
//! [[pass]]
//! source = "bell-flash.wgsl"
//! reach = 0

fn effect(pixel: FxPixel) -> vec4<f32> {
    let color = textureSampleLevel(composition, composition_sampler, pixel.uv, 0.0);
    let age = fx_since(frame.bell_time) * 1000.0 / params.duration;
    if age >= 1.0 {
        return color;
    }
    let edge = min(pixel.position, pixel.size - pixel.position);
    let near = exp(-min(edge.x, edge.y) / (params.width * frame.scale_factor * 0.4));
    let amount = near * params.strength * (1.0 - age) * (1.0 - age);
    return vec4<f32>(mix(color.rgb, params.color.rgb, amount), max(color.a, amount));
}
