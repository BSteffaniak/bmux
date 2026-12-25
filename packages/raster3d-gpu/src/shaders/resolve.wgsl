// What a drawn scene goes through before it shows: its lights, its fog, and (where asked for)
// its finish. Works in 16 x 16 tiles, each lit only by the lights that reach something in it.
// Colours are whole numbers of 0 to 255 between steps, as the CPU keeps them.

override LIT: bool;

struct Settings {
    // Samples across and down; how many lights; what to do (see the flags).
    size: vec2<u32>,
    lights: u32,
    flags: u32,
    // A sample's ray: right = (x + 0.5) * rays.x + rays.y, up = (y + 0.5) * rays.z + rays.w.
    rays: vec4<f32>,
    // Stored depth to 1 / z: stored * depth.x + depth.y. And 1 / the ambient level.
    depth: vec2<f32>,
    inverse_ambient: f32,
    fog_kind: u32,
    fog: vec2<f32>,
    // Samples per pixel, and pixels across and down.
    samples: vec2<f32>,
    view_size: vec2<f32>,
    line_strength: f32,
    // Where the dashes are, in [0, 1).
    line_phase: f32,
    // Colours of 0 to 255.
    sky: vec4<f32>,
    line_color: vec4<f32>,
    // The stars' colour, and how strongly they show.
    star_color: vec4<f32>,
    star_block: vec2<u32>,
    // How far the pattern is moved: a 64-bit number, its low half first.
    star_shift: vec2<u32>,
    // The first row of pixels without stars.
    star_rows: u32,
}

const GRADIENT = 1u;
const STARS = 2u;
const LINES = 4u;
const GRADE = 8u;
const FOG_NONE = 0u;
const FOG_LINEAR = 1u;
const FOG_STEP = 2u;
const FOG_EXPONENTIAL = 3u;

struct Light {
    center: vec3<f32>,
    inverse_reach: f32,
    axis: vec3<f32>,
    inner: f32,
    scale: vec3<f32>,
    outer: f32,
    // A sphere around all it can light.
    bound: vec4<f32>,
    // The levels its strength is rounded to, 0 for none; and whether it has a cone.
    bands: f32,
    cone: u32,
}

@group(0) @binding(0) var<uniform> settings: Settings;
@group(0) @binding(1) var<storage, read> lights: array<Light>;
// The background by row, then the grade of each level, packed.
@group(0) @binding(2) var<storage, read> tables: array<u32>;
@group(0) @binding(3) var colors: texture_2d<f32>;
@group(0) @binding(4) var depths: texture_depth_2d;
@group(0) @binding(5) var output: texture_storage_2d<rgba8unorm, write>;

//@declarations

const WORDS = 32u;
// Lights beyond those the tile's mask has bits for are tried on every sample.
const MASKED = WORDS * 32u;

var<workgroup> nearest: atomic<u32>;
var<workgroup> farthest: atomic<u32>;
var<workgroup> reaching: array<atomic<u32>, WORDS>;

fn rounded(color: vec3<f32>) -> vec3<f32> {
    return floor(clamp(color, vec3<f32>(0.0), vec3<f32>(255.0)) + 0.5);
}

fn mixed(from_color: vec3<f32>, to_color: vec3<f32>, amount: f32) -> vec3<f32> {
    return rounded((to_color - from_color) * amount + from_color);
}

fn unpacked(color: u32) -> vec3<f32> {
    return vec3<f32>(vec3<u32>(color, color >> 8u, color >> 16u) & vec3<u32>(255u));
}

fn ray(at: vec2<f32>) -> vec2<f32> {
    return at * settings.rays.xz + settings.rays.yw;
}

// What light `index` gives a point in camera space.
fn given(index: u32, point: vec3<f32>) -> vec3<f32> {
    let light = &lights[index];
    let delta = point - (*light).center;
    let squared = dot(delta, delta);
    let falloff = 1.0 - squared * (*light).inverse_reach;
    if falloff <= 0.0 {
        return vec3<f32>(0.0);
    }
    var strength = falloff * falloff;
    if (*light).cone != 0u {
        let cosine = select(1.0, dot(delta, (*light).axis) / sqrt(squared), squared > 0.0);
        if (*light).inner <= (*light).outer {
            strength *= select(0.0, 1.0, cosine >= (*light).inner);
        } else {
            strength *= smoothstep((*light).outer, (*light).inner, cosine);
        }
    }
    if (*light).bands > 0.0 {
        strength = floor(strength * (*light).bands + 0.5) / (*light).bands;
    }
    return strength * (*light).scale;
}

fn fog_amount(z: f32) -> f32 {
    switch settings.fog_kind {
        case FOG_LINEAR: { return clamp((z - settings.fog.x) * settings.fog.y, 0.0, 1.0); }
        case FOG_STEP: { return select(0.0, 1.0, z >= settings.fog.x); }
        case FOG_EXPONENTIAL: { return clamp(1.0 - exp(-settings.fog.x * z), 0.0, 1.0); }
        default: { return 0.0; }
    }
}

// 64-bit whole numbers, low half first.

fn product(a: u32, b: u32) -> vec2<u32> {
    let a0 = a & 0xffffu;
    let a1 = a >> 16u;
    let b0 = b & 0xffffu;
    let b1 = b >> 16u;
    let low = a0 * b0;
    let middle = a1 * b0 + (low >> 16u);
    let other = a0 * b1 + (middle & 0xffffu);
    return vec2<u32>((other << 16u) | (low & 0xffffu), a1 * b1 + (middle >> 16u) + (other >> 16u));
}

fn multiplied(a: vec2<u32>, b: vec2<u32>) -> vec2<u32> {
    let low = product(a.x, b.x);
    return vec2<u32>(low.x, low.y + a.x * b.y + a.y * b.x);
}

fn added(a: vec2<u32>, b: vec2<u32>) -> vec2<u32> {
    let low = a.x + b.x;
    return vec2<u32>(low, a.y + b.y + select(0u, 1u, low < a.x));
}

// `value ^ (value >> by)`, for `by` below 32.
fn folded(value: vec2<u32>, by: u32) -> vec2<u32> {
    return value ^ vec2<u32>((value.x >> by) | (value.y << (32u - by)), value.y >> by);
}

// `SplitMix64`'s first output from `value`.
fn scattered(value: vec2<u32>) -> vec2<u32> {
    var z = added(value, vec2<u32>(0x7f4a7c15u, 0x9e3779b9u));
    z = multiplied(folded(z, 30u), vec2<u32>(0x1ce4e5b9u, 0xbf58476du));
    z = multiplied(folded(z, 27u), vec2<u32>(0x133111ebu, 0x94d049bbu));
    return folded(z, 31u);
}

// The remainder of a 64-bit number by a small one, `wrap` being that of 2^32.
fn remainder(value: vec2<u32>, by: u32, wrap: u32) -> u32 {
    return ((value.y % by) * wrap + value.x % by) % by;
}

fn second_byte(bits: vec2<u32>) -> f32 {
    return f32((bits.x >> 8u) & 255u) / 255.0;
}

fn background(pixel: vec2<u32>) -> vec3<f32> {
    let sky = unpacked(tables[pixel.y]);
    if (settings.flags & STARS) == 0u || pixel.y >= settings.star_rows {
        return sky;
    }
    let block = pixel / settings.star_block;
    var seed = added(vec2<u32>(block.x, 0u), settings.star_shift);
    seed ^= vec2<u32>(0x53544152u, block.y << 8u);
    let bits = scattered(seed);
    // 2^32 is 129 more than a multiple of 149.
    if remainder(bits, 149u, 129u) != 0u {
        return sky;
    }
    let amount = settings.star_color.w * (second_byte(bits) * 0.6 + 0.4);
    return mixed(sky, settings.star_color.rgb, amount);
}

fn speed_lines(color: vec3<f32>, at: vec2<f32>) -> vec3<f32> {
    let offset = at / settings.view_size - 0.5;
    let radius = length(offset) * 2.0;
    if radius < 0.72 {
        return color;
    }
    let ray = floor((atan2(offset.y, offset.x) / 6.283185307179586 + 0.5) * 56.0);
    let bits = scattered(vec2<u32>(u32(ray) ^ 0x50454544u, 0x53u));
    if remainder(bits, 3u, 1u) != 0u {
        return color;
    }
    if fract(radius * 5.0 - settings.line_phase - second_byte(bits)) > 0.45 {
        return color;
    }
    let amount = settings.line_strength * min((radius - 0.72) / 0.5, 1.0) * 0.35;
    return mixed(color, settings.line_color.rgb, amount);
}

@compute @workgroup_size(16, 16)
fn resolve(
    @builtin(global_invocation_id) id: vec3<u32>,
    @builtin(workgroup_id) tile: vec3<u32>,
    @builtin(local_invocation_index) index: u32,
) {
    let inside = all(id.xy < settings.size);
    var stored = 0.0;
    if inside {
        stored = textureLoad(depths, id.xy, 0);
    }
    let covered = stored > 0.0;
    let z = 1.0 / (stored * settings.depth.x + settings.depth.y);
    if LIT {
        if covered {
            // Positive numbers have the order of their bits.
            atomicMax(&nearest, bitcast<u32>(stored));
            atomicMax(&farthest, bitcast<u32>(1.0 / stored));
        }
        workgroupBarrier();
        let near_bits = atomicLoad(&nearest);
        if near_bits != 0u {
            let near = 1.0 / (bitcast<f32>(near_bits) * settings.depth.x + settings.depth.y);
            let far_stored = 1.0 / bitcast<f32>(atomicLoad(&farthest));
            let far = 1.0 / (far_stored * settings.depth.x + settings.depth.y);
            // The box every covered sample lies in. Its sides are at the tile's edges, a little
            // more than its samples span, which also covers the rounding.
            let first = ray(vec2<f32>(tile.xy * 16u));
            let last = ray(vec2<f32>(min(tile.xy * 16u + 16u, settings.size)));
            let sides = vec4<f32>(min(first, last), max(first, last));
            let low = vec3<f32>(min(sides.xy * near, sides.xy * far), near);
            let high = vec3<f32>(max(sides.zw * near, sides.zw * far), far);
            for (var number = index; number < min(settings.lights, MASKED); number += 256u) {
                let bound = lights[number].bound;
                let outside = max(max(low - bound.xyz, bound.xyz - high), vec3<f32>(0.0));
                if dot(outside, outside) < bound.w * bound.w {
                    atomicOr(&reaching[number / 32u], 1u << (number % 32u));
                }
            }
        }
        workgroupBarrier();
    }
    if !inside {
        return;
    }
    var color = rounded(textureLoad(colors, id.xy, 0).rgb * 255.0);
    let at = vec2<f32>(id.xy) + 0.5;
    if covered {
        if LIT {
            let point = vec3<f32>(ray(at) * z, z);
            var sum = vec3<f32>(0.0);
            // In the order given, so that the sum is the same every time.
            for (var word = 0u; word < (min(settings.lights, MASKED) + 31u) / 32u; word++) {
                var bits = atomicLoad(&reaching[word]);
                while bits != 0u {
                    sum += given(word * 32u + firstTrailingBit(bits), point);
                    bits &= bits - 1u;
                }
            }
            for (var number = MASKED; number < settings.lights; number++) {
                sum += given(number, point);
            }
            color = rounded(color * (sum * settings.inverse_ambient + 1.0));
        }
        color = mixed(color, settings.sky.rgb, fog_amount(z));
    } else if (settings.flags & GRADIENT) != 0u {
        color = background(vec2<u32>(at / settings.samples));
    }
    //@effects
    if (settings.flags & LINES) != 0u {
        color = speed_lines(color, at / settings.samples);
    }
    if (settings.flags & GRADE) != 0u {
        let grade = u32(settings.view_size.y);
        let level = vec3<u32>(color);
        color = vec3<f32>(
            unpacked(tables[grade + level.r]).r,
            unpacked(tables[grade + level.g]).g,
            unpacked(tables[grade + level.b]).b,
        );
    }
    textureStore(output, id.xy, vec4<f32>(color / 255.0, 1.0));
}
