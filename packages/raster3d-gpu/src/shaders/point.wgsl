// Sprites and streaks: a rectangle of samples each, cut to shape. Positions are in pixels of the
// view, from the rectangle's corner.

struct Shape {
    // The samples it may cover: left, top, and one past right and bottom.
    @location(0) rect: vec4<f32>,
    // A sprite's centre and the inverses of its radii; a streak's position along it at the corner
    // (0 at the tail, 1 at the head), how it changes, and the corner's distance from its line.
    @location(1) a: vec4<f32>,
    // A streak's unit normal, and half its width at the tail and the head.
    @location(2) b: vec4<f32>,
    // A streak's tail and head.
    @location(3) ends: vec4<f32>,
    // The depth at the tail and the head (the same for a sprite), and the head's pixel.
    @location(4) c: vec4<f32>,
    @location(5) coverage: f32,
    @location(6) tail_color: vec4<f32>,
    @location(7) head_color: vec4<f32>,
    @location(8) tag: u32,
    @location(9) kind: u32,
}

const SQUARE = 0u;
const ROUND = 1u;

struct Varying {
    @builtin(position) at: vec4<f32>,
    @location(0) @interpolate(flat) rect: vec4<f32>,
    @location(1) @interpolate(flat) a: vec4<f32>,
    @location(2) @interpolate(flat) b: vec4<f32>,
    @location(3) @interpolate(flat) ends: vec4<f32>,
    @location(4) @interpolate(flat) c: vec4<f32>,
    @location(5) @interpolate(flat) coverage: f32,
    @location(6) @interpolate(flat) tail_color: vec4<f32>,
    @location(7) @interpolate(flat) head_color: vec4<f32>,
    @location(8) @interpolate(flat) tag: u32,
    @location(9) @interpolate(flat) kind: u32,
}

@vertex fn vertex(@builtin(vertex_index) index: u32, shape: Shape) -> Varying {
    let right = index == 1u || index == 2u || index == 4u;
    let bottom = index == 2u || index == 4u || index == 5u;
    let at = vec2<f32>(
        select(shape.rect.x, shape.rect.z, right),
        select(shape.rect.y, shape.rect.w, bottom),
    );
    let clip = at / view.target_size * vec2<f32>(2.0, -2.0) + vec2<f32>(-1.0, 1.0);
    return Varying(
        vec4<f32>(clip, 0.5, 1.0), shape.rect, shape.a, shape.b, shape.ends, shape.c,
        shape.coverage, shape.tail_color, shape.head_color, shape.tag, shape.kind,
    );
}

struct DeepPixel {
    @location(0) color: vec4<f32>,
    @location(1) tag: u32,
    @builtin(frag_depth) depth: f32,
}

@fragment fn shaped(in: Varying) -> DeepPixel {
    if left_out(in.at, in.coverage) {
        discard;
    }
    let local = (in.at.xy - in.rect.xy) / view.samples;
    if in.kind == SQUARE {
        return DeepPixel(in.head_color, in.tag, in.c.y);
    }
    if in.kind == ROUND {
        let delta = (local - in.a.xy) * in.a.zw;
        if dot(delta, delta) > 1.0 {
            discard;
        }
        return DeepPixel(in.head_color, in.tag, in.c.y);
    }
    let along = in.a.x + dot(local, in.a.yz);
    let t = clamp(along, 0.0, 1.0);
    var distance = abs(in.a.w + dot(local, in.b.xy));
    if along <= 0.0 {
        distance = length(local - in.ends.xy);
    } else if along >= 1.0 {
        distance = length(local - in.ends.zw);
    }
    let pixel = floor(in.at.xy / view.samples);
    // The pixel under the head is always drawn, so a streak never vanishes.
    if distance > mix(in.b.z, in.b.w, t) && any(pixel != in.c.zw) {
        discard;
    }
    let color = mix(in.tail_color, in.head_color, t);
    return DeepPixel(kept(color.rgb), in.tag, mix(in.c.x, in.c.y, t));
}
