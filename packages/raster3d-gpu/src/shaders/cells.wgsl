// A drawn view's samples to terminal cells, and to whole pixels.
//
// `encode` is `CellEncoder` of `bmux_tui_components::raster3d`, whose documentation describes the
// algorithm: whole numbers only, and the same answer bit for bit.

struct Settings {
    // Cells across and down (for `average`, pixels).
    cells: vec2<u32>,
    // Pixels per cell, and samples per pixel.
    density: vec2<u32>,
    samples: vec2<u32>,
    flags: u32,
    palette: u32,
    // Channels are rounded to multiples of this, unless it is 0 or 1.
    quantize: u32,
    // How far a channel may be from what the cell showed and still show it.
    hold: u32,
    // How much of |D|^2 is dropped.
    shift: u32,
    unused: u32,
    // The weight of a pattern of so many pixels.
    weights: array<vec4<u32>, 2>,
    // The 16 ANSI colours, packed.
    ansi: array<vec4<u32>, 4>,
}

// Every cell goes to the output, not only those that changed.
const ALL = 1u;
// Ordered dithering.
const ORDERED = 2u;
// The smaller side of a pattern is its foreground.
const DOTS = 4u;
const HOLD = 8u;
// What the cells showed before is of no use.
const FRESH = 16u;

const TRUE_COLOR = 0u;
const XTERM = 1u;

const MOST = 8u;

struct Output {
    // How many cells changed.
    count: atomic<u32>,
    unused: array<u32, 3>,
    // Every cell, four words each; or those that changed, each its number and its four words.
    words: array<u32>,
}

@group(0) @binding(0) var<uniform> settings: Settings;
@group(0) @binding(1) var colors: texture_2d<f32>;
@group(0) @binding(2) var tags: texture_2d<u32>;
// What each cell showed last: its foreground with its pattern above, its background, its tags.
@group(0) @binding(3) var<storage, read_write> cells: array<vec4<u32>>;
@group(0) @binding(4) var<storage, read_write> output: Output;
// The pixels each cell holds, `MOST` words each: 0 for none.
@group(0) @binding(5) var<storage, read_write> held: array<u32>;
@group(0) @binding(6) var averaged: texture_storage_2d<rgba8unorm, write>;

// A row of the 4 x 4 Bayer matrix in each.
const BAYER = array<vec4<u32>, 4>(
    vec4<u32>(0u, 8u, 2u, 10u),
    vec4<u32>(12u, 4u, 14u, 6u),
    vec4<u32>(3u, 11u, 1u, 9u),
    vec4<u32>(15u, 7u, 13u, 5u),
);

fn packed(color: vec3<u32>) -> u32 {
    return color.r | (color.g << 8u) | (color.b << 16u);
}

fn unpacked(color: u32) -> vec3<u32> {
    return vec3<u32>(color, color >> 8u, color >> 16u) & vec3<u32>(255u);
}

// The mean of the samples of the pixel at `at`.
fn pixel(at: vec2<u32>) -> vec3<u32> {
    let first = at * settings.samples;
    let count = settings.samples.x * settings.samples.y;
    var sum = vec3<u32>(count / 2u);
    for (var y = 0u; y < settings.samples.y; y++) {
        for (var x = 0u; x < settings.samples.x; x++) {
            let sample = textureLoad(colors, first + vec2<u32>(x, y), 0).rgb;
            sum += vec3<u32>(sample * 255.0 + 0.5);
        }
    }
    return sum / count;
}

fn quantized(color: vec3<u32>) -> vec3<u32> {
    let step = settings.quantize;
    if step <= 1u {
        return color;
    }
    return min((color + step / 2u) / step * step, vec3<u32>(255u));
}

// A colour of the palette: how a cell names it, and how it looks.
struct Ink {
    name: u32,
    color: vec3<u32>,
}

fn distance_between(a: vec3<u32>, b: vec3<u32>) -> i32 {
    let delta = vec3<i32>(a) - vec3<i32>(b);
    return dot(delta, delta);
}

fn nearest_xterm(color: vec3<u32>) -> Ink {
    let above = select((color - 35u) / 40u, vec3<u32>(1u), color < vec3<u32>(115u));
    let level = select(above, vec3<u32>(0u), color < vec3<u32>(48u));
    let cube = select(level * 40u + 55u, vec3<u32>(0u), level == vec3<u32>(0u));
    let sum = i32(color.r + color.g + color.b);
    let step = u32(clamp((sum - 9) / 30, 0, 23));
    let grey = vec3<u32>(8u + 10u * step);
    if distance_between(color, grey) < distance_between(color, cube) {
        return Ink(232u + step, grey);
    }
    return Ink(16u + 36u * level.r + 6u * level.g + level.b, cube);
}

fn nearest_ansi(color: vec3<u32>) -> Ink {
    var best = 0x7fffffff;
    var ink = Ink(0u, vec3<u32>(0u));
    for (var index = 0u; index < 16u; index++) {
        let candidate = unpacked(settings.ansi[index / 4u][index % 4u]);
        let distance = distance_between(color, candidate);
        if distance < best {
            best = distance;
            ink = Ink(index, candidate);
        }
    }
    return ink;
}

fn nearest(color: vec3<u32>) -> Ink {
    switch settings.palette {
        case TRUE_COLOR: { return Ink(packed(color), color); }
        case XTERM: { return nearest_xterm(color); }
        default: { return nearest_ansi(color); }
    }
}

// `color` as the ordered dither leaves the pixel at `at`.
fn dithered(color: vec3<u32>, at: vec2<u32>) -> vec3<u32> {
    let step = select(96, 40, settings.palette == XTERM);
    var bayer = BAYER;
    let level = i32(bayer[at.y % 4u][at.x % 4u]);
    let offset = (level * 2 + 1) * step / 32 - step / 2;
    let moved = clamp(vec3<i32>(quantized(color)) + offset, vec3<i32>(0), vec3<i32>(255));
    return nearest(vec3<u32>(moved)).color;
}

// How a cell names a side of colour `color`.
fn side(color: vec3<u32>) -> u32 {
    if (settings.flags & ORDERED) != 0u {
        return nearest(color).name;
    }
    return nearest(quantized(color)).name;
}

// The best pattern of `count` pixels that are not all one colour. It leaves out the last.
fn fitted(pixels: ptr<function, array<vec3<u32>, MOST>>, count: u32) -> u32 {
    var sum = vec3<i32>(0);
    for (var index = 0u; index < count; index++) {
        sum += vec3<i32>((*pixels)[index]);
    }
    var moment = vec3<i32>(0);
    var pattern = 0u;
    var best = 0u;
    var chosen = 0u;
    // Each pattern once, one pixel changing from each to the next (a Gray code).
    for (var step = 1u; step < (1u << (count - 1u)); step++) {
        let index = firstTrailingBit(step);
        let bit = 1u << index;
        pattern ^= bit;
        let offset = vec3<i32>((*pixels)[index]) * i32(count) - sum;
        moment += select(-offset, offset, (pattern & bit) != 0u);
        let size = countOneBits(pattern);
        let square = u32(dot(moment, moment)) >> settings.shift;
        let score = square * settings.weights[size / 4u][size % 4u];
        if score > best || (score == best && pattern < chosen) {
            best = score;
            chosen = pattern;
        }
    }
    return chosen;
}

@compute @workgroup_size(8, 8)
fn encode(@builtin(global_invocation_id) id: vec3<u32>) {
    if any(id.xy >= settings.cells) {
        return;
    }
    let number = id.y * settings.cells.x + id.x;
    let count = settings.density.x * settings.density.y;
    let first = id.xy * settings.density;
    var pixels: array<vec3<u32>, MOST>;
    for (var index = 0u; index < count; index++) {
        let at = vec2<u32>(index % settings.density.x, index / settings.density.x);
        pixels[index] = pixel(first + at);
    }

    if (settings.flags & HOLD) != 0u {
        var close = (settings.flags & FRESH) == 0u;
        for (var index = 0u; index < count; index++) {
            let before = held[number * MOST + index];
            let apart = abs(vec3<i32>(unpacked(before)) - vec3<i32>(pixels[index]));
            close &= before != 0u && all(apart <= vec3<i32>(i32(settings.hold)));
        }
        for (var index = 0u; index < count; index++) {
            if close {
                pixels[index] = unpacked(held[number * MOST + index]);
            } else {
                held[number * MOST + index] = packed(pixels[index]) | 0xff000000u;
            }
        }
    }

    if (settings.flags & ORDERED) != 0u {
        for (var index = 0u; index < count; index++) {
            let at = vec2<u32>(index % settings.density.x, index / settings.density.x);
            pixels[index] = dithered(pixels[index], first + at);
        }
    }

    // Which pixels show the foreground, and the colours of both sides.
    var pattern = 1u;
    var one = true;
    for (var index = 1u; index < count; index++) {
        one &= all(pixels[index] == pixels[0]);
    }
    if count > 2u && !one {
        pattern = fitted(&pixels, count);
        if (settings.flags & DOTS) != 0u && countOneBits(pattern) > count / 2u {
            pattern ^= (1u << count) - 1u;
        }
    }
    var sums = array<vec3<u32>, 2>(vec3<u32>(0u), vec3<u32>(0u));
    for (var index = 0u; index < count; index++) {
        sums[(pattern >> index) & 1u] += pixels[index];
    }
    let shown = countOneBits(pattern);
    let hidden = count - shown;
    let foreground = side((sums[1] + shown / 2u) / shown);
    let background = side((sums[0] + hidden / 2u) / hidden);
    if foreground == background {
        pattern = 0u;
    }

    let size = settings.density * settings.samples;
    let corner = id.xy * size + vec2<u32>(size.x / 2u, 0u);
    let cell = vec4<u32>(
        foreground | (pattern << 24u),
        background,
        textureLoad(tags, corner + vec2<u32>(0u, size.y / 4u), 0).r,
        textureLoad(tags, corner + vec2<u32>(0u, size.y * 3u / 4u), 0).r,
    );
    let changed = any(cells[number] != cell);
    var slot = 0u;
    if changed {
        cells[number] = cell;
        slot = atomicAdd(&output.count, 1u);
    }
    if (settings.flags & ALL) != 0u {
        for (var word = 0u; word < 4u; word++) {
            output.words[number * 4u + word] = cell[word];
        }
    } else if changed {
        output.words[slot * 5u] = number;
        for (var word = 0u; word < 4u; word++) {
            output.words[slot * 5u + 1u + word] = cell[word];
        }
    }
}

// Each pixel the mean of its samples.
@compute @workgroup_size(8, 8)
fn average(@builtin(global_invocation_id) id: vec3<u32>) {
    if all(id.xy < settings.cells) {
        textureStore(averaged, id.xy, vec4<f32>(vec3<f32>(pixel(id.xy)) / 255.0, 1.0));
    }
}
