//! [shader]
//! name = "focus-dim"
//! version = "1"
//! description = "Dims panes without focus. Put it on `all-panes`: it eases in and out"
//! author = "bmux"
//! license = "MPL-2.0"
//! targets = ["pane"]
//!
//! [animation]
//! mode = "on-change"
//! fps = 0
//! settle_ms = 250
//!
//! [[parameter]]
//! name = "dim"
//! about = "How much light an unfocused pane loses"
//! type = "float"
//! default = 0.3
//!
//! [[parameter]]
//! name = "desaturate"
//! type = "float"
//! default = 0.4
//!
//! [[parameter]]
//! name = "ease"
//! unit = "ms"
//! type = "float"
//! max = 200.0
//! default = 150.0
//!
//! [reduced]
//! ease = 0.0
//!
//! [[pass]]
//! source = "focus-dim.wgsl"
//! reach = 0

fn effect(pixel: FxPixel) -> vec4<f32> {
    let color = textureSampleLevel(composition, composition_sampler, pixel.uv, 0.0);
    let change = select(frame.unfocus_time, frame.focus_time, frame.focus != 0);
    let part = smoothstep(0.0, 1.0, fx_since(change) * 1000.0 / max(params.ease, 1.0));
    let away = select(part, 1.0 - part, frame.focus != 0);
    let light = fx_to_linear(color.rgb);
    let grey = mix(light, vec3<f32>(fx_luma(light)), params.desaturate * away);
    return vec4<f32>(fx_to_srgb(grey * (1.0 - params.dim * away)), color.a);
}
