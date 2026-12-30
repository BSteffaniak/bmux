// What every pass knows of the frame.
struct Frame {
    size: vec2f,        // pixels
    pointer: vec2f,     // pixels
    light: vec2f,       // where the warm light is, pixels
    time: f32,
    dawn: f32,          // how much of the sky is lit, 0 to 1
    warmth: f32,        // how strong the warm light is
    dive: f32,          // how far into a session, 0 to 1
    perspective: f32,   // the eye's distance, pixels
    seed: f32,
    night: vec4f,       // linear colours
    low: vec4f,
    high: vec4f,
    warm: vec4f,
    view: vec4f,        // where the scene is seen from, in its own terms
    push: vec2f,        // where things rush to, and how fast
    tube: vec2f,        // how much the window is an old monitor, and how warm it is, 0 to 1
    touches: array<vec4f, 8>,  // where in pixels, seconds ago, how strongly
}
@group(0) @binding(0) var<uniform> frame: Frame;

fn hash(p: vec2f) -> f32 {
    var q = fract(p * vec2f(123.34, 456.21));
    q += dot(q, q + 45.32);
    return fract(q.x * q.y);
}

fn noise(p: vec2f) -> f32 {
    let i = floor(p);
    let f = fract(p);
    let u = f * f * f * (f * (f * 6.0 - 15.0) + 10.0);
    return mix(
        mix(hash(i), hash(i + vec2f(1.0, 0.0)), u.x),
        mix(hash(i + vec2f(0.0, 1.0)), hash(i + vec2f(1.0, 1.0)), u.x),
        u.y,
    );
}

fn cloud(p: vec2f) -> f32 {
    var sum = 0.0;
    var weight = 0.5;
    var q = p;
    for (var i = 0; i < 4; i++) {
        sum += weight * noise(q);
        q = mat2x2f(1.6, 1.2, -1.2, 1.6) * q + 7.3;
        weight *= 0.5;
    }
    return sum;
}

// The rings that touches send out, at `pixel`: which way and how much they push. `flat` makes
// them lie down, `speed` is in heights a second.
fn rings(pixel: vec2f, flat: f32, speed: f32, fine: f32) -> vec2f {
    var push = vec2f(0.0);
    for (var i = 0; i < 8; i++) {
        let touch = frame.touches[i];
        let away = (pixel - touch.xy) / frame.size.y * vec2f(1.0, flat);
        let r = length(away) + 0.0001;
        let front = r - touch.z * speed;
        let wave = sin(front * fine) * exp(-front * front * fine * fine * 0.022);
        push += away / r * wave * touch.w * exp(-touch.z * 1.7) * smoothstep(0.0, 0.04, touch.z);
    }
    return push;
}

fn box(p: vec2f, half: vec2f, radius: f32) -> f32 {
    let q = abs(p) - half + radius;
    return length(max(q, vec2f(0.0))) + min(max(q.x, q.y), 0.0) - radius;
}

struct Whole {
    @builtin(position) position: vec4f,
    @location(0) uv: vec2f,
}

@vertex
fn whole(@builtin(vertex_index) index: u32) -> Whole {
    let uv = vec2f(f32((index << 1u) & 2u), f32(index & 2u));
    return Whole(vec4f(uv * vec2f(2.0, -2.0) + vec2f(-1.0, 1.0), 0.0, 1.0), uv);
}
