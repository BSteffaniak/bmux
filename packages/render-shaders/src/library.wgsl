// What every WGSL shader of bmux can call. This text follows the shader's own source, so the
// line numbers of the source stay as they are. Everything here starts with `fx_`.

/// The pixel a shader works out.
struct FxPixel {
    /// 0 to 1 across the target, from its top left corner.
    uv: vec2<f32>,
    /// In pixels of the texture this pass draws; pixel centres are at .5.
    position: vec2<f32>,
    /// Size of that texture.
    size: vec2<f32>,
}

/// 32 random bits from 32 bits (PCG).
fn fx_random(value: u32) -> u32 {
    let state = value * 747796405u + 2891336453u;
    let word = ((state >> ((state >> 28u) + 4u)) ^ state) * 277803737u;
    return (word >> 22u) ^ word;
}

/// 0 to 1, different for every whole-numbered point and seed.
fn fx_hash(point: vec2<f32>, seed: f32) -> f32 {
    let p = vec2<u32>(vec2<i32>(floor(point)));
    let bits = fx_random(p.x ^ fx_random(p.y ^ fx_random(bitcast<u32>(seed))));
    return f32(bits >> 8u) / 16777215.0;
}

/// Smooth noise, 0 to 1, that changes over a distance of 1.
fn fx_noise(point: vec2<f32>, seed: f32) -> f32 {
    let cell = floor(point);
    let part = fract(point);
    let ease = part * part * (3.0 - 2.0 * part);
    let top = mix(fx_hash(cell, seed), fx_hash(cell + vec2<f32>(1.0, 0.0), seed), ease.x);
    let bottom = mix(fx_hash(cell + vec2<f32>(0.0, 1.0), seed), fx_hash(cell + 1.0, seed), ease.x);
    return mix(top, bottom, ease.y);
}

/// Light from an sRGB value.
fn fx_to_linear(color: vec3<f32>) -> vec3<f32> {
    let low = color / 12.92;
    let high = pow((max(color, vec3<f32>(0.0)) + 0.055) / 1.055, vec3<f32>(2.4));
    return select(high, low, color <= vec3<f32>(0.04045));
}

/// The same to within half of an 8-bit step, for full-size passes that read many pixels.
fn fx_to_linear_fast(color: vec3<f32>) -> vec3<f32> {
    let c = clamp(color, vec3<f32>(0.0), vec3<f32>(1.0));
    return c * (0.066442 + c * (0.195225 + c * (1.767918 + c * (-1.775451 + c * 0.749634))));
}

/// The sRGB value of light. What the target takes.
fn fx_to_srgb(color: vec3<f32>) -> vec3<f32> {
    let low = color * 12.92;
    let high = 1.055 * pow(max(color, vec3<f32>(0.0)), vec3<f32>(1.0 / 2.4)) - 0.055;
    return select(high, low, color <= vec3<f32>(0.0031308));
}

/// How bright light looks, 0 to 1 for linear light of 0 to 1.
fn fx_luma(linear: vec3<f32>) -> f32 {
    return dot(linear, vec3<f32>(0.2126, 0.7152, 0.0722));
}

/// Seconds since one of the frame's times.
fn fx_since(time: f32) -> f32 {
    return max(frame.time - time, 0.0);
}

/// The cursor's left, top, width and height.
fn fx_cursor() -> vec4<f32> {
    return vec4<f32>(frame.cursor.x, frame.cursor.y - frame.cursor.w, frame.cursor.zw);
}

/// The previous cursor's left, top, width and height.
fn fx_previous_cursor() -> vec4<f32> {
    let cursor = frame.previous_cursor;
    return vec4<f32>(cursor.x, cursor.y - cursor.w, cursor.zw);
}

/// A slow random wave, -1 to 1, that swings `rate` times a second and never faster than the
/// user's flicker limit. Use it for anything that changes the brightness of a large area.
fn fx_flicker(rate: f32) -> f32 {
    // One period of the noise is two of its steps: up and down.
    let steps = frame.time * min(rate, frame.flicker_limit) * 2.0;
    return fx_noise(vec2<f32>(steps, 0.5), 7.0) * 2.0 - 1.0;
}

/// Whether a point lies in the picture.
fn fx_inside(uv: vec2<f32>) -> bool {
    return all(uv >= vec2<f32>(0.0)) && all(uv <= vec2<f32>(1.0));
}

/// Distance to a rectangle given by its middle and half its size; negative inside.
fn fx_rectangle(point: vec2<f32>, middle: vec2<f32>, half_size: vec2<f32>) -> f32 {
    let d = abs(point - middle) - half_size;
    return length(max(d, vec2<f32>(0.0))) + min(max(d.x, d.y), 0.0);
}

fn fx_bend(uv: vec2<f32>, amount: f32) -> vec2<f32> {
    let c = uv * 2.0 - 1.0;
    return c * ((1.0 + amount * dot(c, c)) / (1.0 + amount)) * 0.5 + 0.5;
}

/// The warps a manifest can declare. `fx_warp(uv)` applies the declared ones.
fn fx_barrel(uv: vec2<f32>, amount: f32) -> vec2<f32> {
    return fx_bend(uv, clamp(amount, 0.0, 0.3));
}

fn fx_pincushion(uv: vec2<f32>, amount: f32) -> vec2<f32> {
    return fx_bend(uv, -clamp(amount, 0.0, 0.15));
}

fn fx_scale_offset(uv: vec2<f32>, scale: f32, offset_x: f32, offset_y: f32) -> vec2<f32> {
    return (uv - 0.5 - vec2<f32>(offset_x, offset_y)) / max(scale, 0.01) + 0.5;
}

fn fx_jitter(uv: vec2<f32>, amplitude: f32, rate: f32, seed: f32) -> vec2<f32> {
    let step = u32(max(floor(frame.time * rate), 0.0));
    let random = fx_random(step + u32(max(seed, 0.0)) * 7919u);
    let part = vec2<f32>(f32(random & 65535u), f32(random >> 16u)) / 65535.0 * 2.0 - 1.0;
    return uv + part * amplitude / max(frame.target_size, vec2<f32>(1.0));
}
