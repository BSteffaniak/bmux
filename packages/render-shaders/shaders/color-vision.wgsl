//! [shader]
//! name = "color-vision"
//! version = "1"
//! description = "Moves colours that a colour-blind reader mixes up to ones they can tell apart, or shows what they see"
//! author = "bmux"
//! license = "MPL-2.0"
//!
//! [[parameter]]
//! name = "kind"
//! about = "Missing red (protan), green (deutan) or blue (tritan) cones, or no colour vision at all"
//! type = "enum"
//! choices = ["protan", "deutan", "tritan", "mono"]
//! default = "deutan"
//!
//! [[parameter]]
//! name = "action"
//! type = "enum"
//! choices = ["correct", "simulate"]
//! default = "correct"
//!
//! [[parameter]]
//! name = "strength"
//! type = "float"
//! default = 1.0
//!
//! [[parameter]]
//! name = "contrast"
//! about = "Drives light and dark apart, for low vision"
//! type = "float"
//! min = 0.5
//! max = 2.0
//! default = 1.0
//!
//! [[pass]]
//! source = "color-vision.wgsl"
//! reach = 0

// Linear sRGB to what the three kinds of cones take in (Hunt, Pointer and Estevez, for D65),
// and back.
fn cones(color: vec3<f32>) -> vec3<f32> {
    return vec3<f32>(
        dot(color, vec3<f32>(0.31399022, 0.63951294, 0.04649755)),
        dot(color, vec3<f32>(0.15537241, 0.75789446, 0.08670142)),
        dot(color, vec3<f32>(0.01775239, 0.10944209, 0.87256922)),
    );
}

fn from_cones(cones: vec3<f32>) -> vec3<f32> {
    return vec3<f32>(
        dot(cones, vec3<f32>(5.47221206, -4.6419601, 0.16963708)),
        dot(cones, vec3<f32>(-1.1252419, 2.29317094, -0.1678952)),
        dot(cones, vec3<f32>(0.02980165, -0.19318073, 1.16364789)),
    );
}

/// What somebody without one kind of cone sees: its answer is worked out from the other two, so
/// that white and blue (for the blue cones: white and red) stay as they are.
fn seen(color: vec3<f32>) -> vec3<f32> {
    if params.kind == KIND_MONO {
        return vec3<f32>(fx_luma(color));
    }
    var c = cones(color);
    if params.kind == KIND_PROTAN {
        c.x = 1.05118294 * c.y - 0.05116099 * c.z;
    } else if params.kind == KIND_DEUTAN {
        c.y = 0.9513092 * c.x + 0.04866992 * c.z;
    } else {
        c.z = -0.86744736 * c.x + 1.86727089 * c.y;
    }
    return from_cones(c);
}

fn effect(pixel: FxPixel) -> vec4<f32> {
    let color = textureSampleLevel(composition, composition_sampler, pixel.uv, 0.0);
    let light = fx_to_linear(color.rgb);
    var out = seen(light);
    if params.action == ACTION_CORRECT && params.kind != KIND_MONO {
        // What is lost moves to the channels that are still told apart.
        let lost = light - out;
        var moved = vec3<f32>(0.0, lost.r * 0.7 + lost.g, lost.r * 0.7 + lost.b);
        if params.kind == KIND_TRITAN {
            moved = vec3<f32>(lost.r + lost.b * 0.7, lost.g + lost.b * 0.7, 0.0);
        }
        out = light + moved;
    }
    out = mix(light, out, params.strength);
    let shown = fx_to_srgb(clamp(out, vec3<f32>(0.0), vec3<f32>(1.0)));
    let apart = (shown - 0.5) * params.contrast + 0.5;
    return vec4<f32>(clamp(apart, vec3<f32>(0.0), vec3<f32>(1.0)), color.a);
}
