//! [shader]
//! name = "cursor-trail"
//! version = "1"
//! description = "The cursor glides to its new place and leaves a short trail"
//! author = "bmux"
//! license = "MPL-2.0"
//!
//! [animation]
//! mode = "on-change"
//! fps = 0
//! settle_ms = 600
//!
//! [[parameter]]
//! name = "duration"
//! unit = "ms"
//! type = "float"
//! min = 40.0
//! max = 600.0
//! step = 10.0
//! default = 180.0
//!
//! [[parameter]]
//! name = "strength"
//! type = "float"
//! default = 0.7
//!
//! [[parameter]]
//! name = "softness"
//! about = "Width of the trail's soft edge"
//! unit = "px"
//! type = "float"
//! min = 0.5
//! max = 16.0
//! default = 1.5
//!
//! [[parameter]]
//! name = "shortest"
//! about = "Moves shorter than this many cells leave no trail, so typing stays calm"
//! type = "float"
//! max = 20.0
//! step = 0.5
//! default = 1.5
//!
//! [[parameter]]
//! name = "own_color"
//! about = "Use `color` instead of the cursor's own"
//! type = "bool"
//! default = false
//!
//! [[parameter]]
//! name = "color"
//! type = "color"
//! default = "#59d8ff"
//!
//! [reduced]
//! strength = 0.0
//!
//! [[pass]]
//! source = "cursor-trail.wgsl"

/// Distance to the convex hull of two boxes of one size, `start` and `to` being their middles.
fn hull(point: vec2<f32>, start: vec2<f32>, to: vec2<f32>, half_size: vec2<f32>) -> f32 {
    let along = to - start;
    let boxes = min(fx_rectangle(point, start, half_size), fx_rectangle(point, to, half_size));
    let way = length(along);
    if way < 0.001 {
        return boxes;
    }
    // Between the boxes, the hull is a strip as wide as a box looks along the way.
    let direction = along / way;
    let across = vec2<f32>(-direction.y, direction.x);
    let reach = dot(abs(across), half_size);
    let place = point - start;
    let part = dot(place, direction);
    let strip = max(abs(dot(place, across)) - reach, max(-part, part - way));
    return min(boxes, strip);
}

fn effect(pixel: FxPixel) -> vec4<f32> {
    let color = textureSampleLevel(composition, composition_sampler, pixel.uv, 0.0);
    let age = fx_since(frame.cursor_change_time) * 1000.0 / params.duration;
    let now = fx_cursor();
    let before = fx_previous_cursor();
    let to = now.xy + now.zw * 0.5;
    let start = before.xy + before.zw * 0.5;
    let cells = length((to - start) / max(frame.cell_size, vec2<f32>(1.0)));
    if age >= 1.0 || frame.cursor_visible == 0 || before.z <= 0.0 || cells < params.shortest {
        return color;
    }
    // The tail leaves at once and arrives last.
    let tail = mix(start, to, 1.0 - pow(1.0 - age, 3.0));
    let size = mix(before.zw, now.zw, clamp(age, 0.0, 1.0)) * 0.5;
    let distance = hull(pixel.position, tail, to, size);
    let soft = params.softness * frame.scale_factor;
    // Thin towards the tail.
    let way = max(length(to - start), 1.0);
    let fade = 1.0 - 0.7 * clamp(length(pixel.position - to) / way, 0.0, 1.0);
    let amount = smoothstep(soft, 0.0, distance) * fade * params.strength * (1.0 - age * age);
    // The cursor itself, and the text on it, stay as they are.
    let own = fx_rectangle(pixel.position, to, now.zw * 0.5) < 0.0;
    let trail = select(frame.cursor_color.rgb, params.color.rgb, params.own_color != 0);
    return vec4<f32>(mix(color.rgb, trail, select(amount, 0.0, own)), max(color.a, select(amount, 0.0, own)));
}
