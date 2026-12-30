// Things that hang in the scene: cards of glass, ink, light and lines.
struct Sprite {
    @location(0) center: vec4f,  // x, y, z in pixels from the middle; its opacity
    @location(1) size: vec4f,    // width, height, corner radius, kind
    @location(2) turn: vec4f,    // yaw, pitch; how far light spreads around it; picture brightness
    @location(3) color: vec4f,   // linear
    @location(4) more: vec4f,    // by kind
}

struct Point {
    @builtin(position) position: vec4f,
    @location(0) local: vec2f,
    @location(1) @interpolate(flat) size: vec4f,
    @location(2) @interpolate(flat) turn: vec4f,
    @location(3) @interpolate(flat) color: vec4f,
    @location(4) @interpolate(flat) more: vec4f,
    @location(5) @interpolate(flat) opacity: f32,
}

const CARD = 0.0;
const INK = 1.0;
const PILL = 2.0;
const GLOW = 3.0;
const SHADE = 4.0;

@group(1) @binding(0) var picture: texture_2d<f32>;
@group(1) @binding(1) var smoothly: sampler;
@group(2) @binding(0) var behind: texture_2d<f32>;

@vertex
fn place(sprite: Sprite, @builtin(vertex_index) index: u32) -> Point {
    let corner = vec2f(f32(index & 1u), f32(index >> 1u)) * 2.0 - 1.0;
    let local = corner * (sprite.size.xy * 0.5 + sprite.turn.z + 2.0);
    let yaw = vec2f(cos(sprite.turn.x), sin(sprite.turn.x));
    let pitch = vec2f(cos(sprite.turn.y), sin(sprite.turn.y));
    let tipped = vec3f(local.x, local.y * pitch.x, local.y * pitch.y);
    let turned = vec3f(tipped.x * yaw.x + tipped.z * yaw.y, tipped.y, tipped.z * yaw.x - tipped.x * yaw.y);
    let world = turned + sprite.center.xyz;
    let w = max((frame.perspective - world.z) / frame.perspective, 0.02);
    let half = frame.size * 0.5;
    return Point(
        vec4f(world.x / half.x, -world.y / half.y, 0.5 * w, w),
        local, sprite.size, sprite.turn, sprite.color, sprite.more, sprite.center.w,
    );
}

fn box(p: vec2f, half: vec2f, radius: f32) -> f32 {
    let q = abs(p) - half + radius;
    return length(max(q, vec2f(0.0))) + min(max(q.x, q.y), 0.0) - radius;
}

@fragment
fn draw(in: Point) -> @location(0) vec4f {
    let half = in.size.xy * 0.5;
    let kind = in.size.w;
    let uv = in.local / in.size.xy + 0.5;
    let ink = textureSample(picture, smoothly, uv);
    let radius = min(in.size.z, min(half.x, half.y));
    let d = box(in.local, half, radius);
    let soft = max(fwidth(d), 0.0001);
    let inside = 1.0 - smoothstep(-soft, soft * 0.5, d);

    if kind == INK {
        let shown = step(abs(uv.x - 0.5), 0.5) * step(abs(uv.y - 0.5), 0.5);
        return ink * vec4f(in.color.rgb, 1.0) * vec4f(vec3f(in.turn.w), 1.0) * in.opacity * shown;
    }
    if kind == GLOW {
        let r = length(in.local / (half + in.turn.z));
        let light = pow(max(0.0, 1.0 - r), 2.6);
        return vec4f(in.color.rgb * light * in.opacity, 0.0);
    }
    if kind == SHADE {
        let far = max(d, 0.0) / max(in.turn.z, 1.0);
        return vec4f(0.0, 0.0, 0.0, in.color.a * exp(-far * far * 5.0) * in.opacity);
    }
    if kind == PILL {
        let line = 1.0 - smoothstep(in.more.x - soft, in.more.x + soft * 0.5, abs(d + in.more.x));
        let up = 0.65 + 0.7 * smoothstep(half.y, -half.y, in.local.y);
        let fill = in.color.rgb * in.color.a * inside;
        let rim = in.color.rgb * in.more.y * line * up;
        return vec4f(fill + rim, in.color.a * inside + in.more.z * inside) * in.opacity;
    }

    // CARD. `more`: warmth, how much of it is there, how lit its edge is, a sheen's place.
    let at = in.position.xy / frame.size;
    let air = textureSampleLevel(behind, smoothly, at, 0.0).rgb;
    let warm = frame.warm.rgb;

    // Light on the edge comes from above and from wherever the pointer and the lamp are.
    let normal = normalize(vec2f(dpdx(d), dpdy(d)) + vec2f(0.0, 0.00001));
    let above = 0.30 + 0.70 * max(0.0, -normal.y);
    let pointer = exp(-distance(in.position.xy, frame.pointer) / (frame.size.y * 0.16));
    let line = (1.0 - smoothstep(0.0, soft * 1.2, abs(d + soft) - soft * 0.35)) * inside;
    let rim = (mix(vec3f(0.30, 0.42, 0.52), warm, in.more.x) * above * in.more.z + warm * pointer * 0.9) * line;

    let glass = air * 0.55 + frame.night.rgb * 0.9;
    var face = mix(glass, ink.rgb + glass * (1.0 - ink.a), in.more.y) * in.turn.w;
    let band = (uv.x + uv.y * 0.35) - in.more.w;
    face += vec3f(0.55, 0.75, 0.9) * exp(-band * band * 60.0) * 0.05;
    face += warm * pointer * 0.012;

    // Around it: the light it gives off.
    let far = max(d, 0.0) / max(in.turn.z, 1.0);
    let halo = in.color.rgb * in.color.a * (0.75 * pow(max(0.0, 1.0 - far), 4.0) + 0.6 * exp(-far * 16.0) * (1.0 - far)) * step(far, 1.0) * (1.0 - inside);
    return vec4f((face * inside + rim) + halo, inside) * in.opacity;
}
