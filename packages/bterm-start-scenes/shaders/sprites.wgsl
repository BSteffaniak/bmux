// Things that hang in the scene: cards of glass, ink, light and lines.
struct Sprite {
    @location(0) center: vec4f,  // x, y, z in pixels from the middle; its opacity
    @location(1) size: vec4f,    // width, height, corner radius, kind
    @location(2) turn: vec4f,    // yaw, pitch; how far light spreads around it; picture brightness
    @location(3) color: vec4f,   // linear
    @location(4) more: vec4f,    // by kind
    @location(5) seen: vec4f,    // how much of the ink is seen, from its top left corner
}

struct Point {
    @builtin(position) position: vec4f,
    @location(0) local: vec2f,
    @location(1) @interpolate(flat) size: vec4f,
    @location(2) @interpolate(flat) turn: vec4f,
    @location(3) @interpolate(flat) color: vec4f,
    @location(4) @interpolate(flat) more: vec4f,
    @location(5) @interpolate(flat) opacity: f32,
    @location(6) @interpolate(flat) seen: f32,
}

const CARD = 0.0;
const INK = 1.0;
const PILL = 2.0;
const GLOW = 3.0;
const SHADE = 4.0;
const WORLD = 5.0;
const NEWBORN = 6.0;
const CHANNEL = 7.0;
const MIRROR = 8.0;
const RAIN = 9.0;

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
        local, sprite.size, sprite.turn, sprite.color, sprite.more, sprite.center.w, sprite.seen.x,
    );
}

fn hash3(p: vec3f) -> f32 {
    var q = fract(p * vec3f(0.1031, 0.1030, 0.0973));
    q += dot(q, q.yxz + 33.33);
    return fract((q.x + q.y) * q.z);
}

fn noise3(p: vec3f) -> f32 {
    let i = floor(p);
    let f = fract(p);
    let u = f * f * (3.0 - 2.0 * f);
    let e = vec2f(0.0, 1.0);
    return mix(
        mix(mix(hash3(i), hash3(i + e.yxx), u.x), mix(hash3(i + e.xyx), hash3(i + e.yyx), u.x), u.y),
        mix(mix(hash3(i + e.xxy), hash3(i + e.yxy), u.x), mix(hash3(i + e.xyy), hash3(i + e.yyy), u.x), u.y),
        u.z,
    );
}

fn cloud3(p: vec3f, fine: i32) -> f32 {
    var sum = 0.0;
    var weight = 0.5;
    var q = p;
    for (var i = 0; i < fine; i++) {
        sum += weight * noise3(q);
        q = q.yzx * 2.03 + 11.7;
        weight *= 0.5;
    }
    return sum;
}

fn spin(p: vec3f, by: f32) -> vec3f {
    let c = cos(by);
    let s = sin(by);
    return vec3f(p.x * c + p.z * s, p.y, p.z * c - p.x * s);
}

// Where the sun is, seen from every world: up on the left, a little before them.
const SUN = vec3f(-0.80, -0.50, 0.16);

// A world. `more`: which one (0 to 1), how much goes on there, how awake it is, how far it turned.
fn world(p: vec2f, soft: f32, more: vec4f) -> vec4f {
    let which = more.x;
    let awake = more.z;
    let r = length(p);
    let sun = normalize(SUN);
    let kind = fract(which * 7.31);
    let hue = fract(which * 3.77);

    // Colours of its own: two of the ground, one of the air.
    var deep = vec3f(0.30, 0.10, 0.035); // rust under a pale sky
    var pale = vec3f(0.86, 0.50, 0.26);
    var air = vec3f(0.95, 0.48, 0.24);
    if hue > 0.8 { // jade
        deep = vec3f(0.012, 0.13, 0.12); pale = vec3f(0.46, 0.74, 0.58); air = vec3f(0.18, 0.85, 0.68);
    } else if hue > 0.6 { // cobalt
        deep = vec3f(0.015, 0.05, 0.22); pale = vec3f(0.36, 0.56, 0.88); air = vec3f(0.20, 0.46, 1.0);
    } else if hue > 0.4 { // violet and rose
        deep = vec3f(0.085, 0.030, 0.17); pale = vec3f(0.80, 0.44, 0.50); air = vec3f(0.52, 0.34, 1.0);
    } else if hue > 0.2 { // sand and ivory
        deep = vec3f(0.20, 0.10, 0.045); pale = vec3f(0.84, 0.70, 0.50); air = vec3f(0.92, 0.70, 0.42);
    }

    var color = vec3f(0.0);
    var there = 0.0;
    if r < 1.0 + soft {
        let z = sqrt(max(0.0, 1.0 - r * r));
        let normal = vec3f(p, z);
        // Leaning a little, and turning.
        let lean = (hue - 0.5) * 0.9;
        let tipped = vec3f(p.x * cos(lean) + p.y * sin(lean), p.y * cos(lean) - p.x * sin(lean), z);
        let at = spin(tipped, more.w);
        var ground: vec3f;
        var wet = 0.0;
        var land = 0.0;
        if kind < 0.42 {
            // Bands of gas, stirred where they meet.
            let stir = cloud3(at * vec3f(2.2, 5.0, 2.2) + which * 40.0, 4) - 0.47;
            let band = at.y * 7.5 + stir * 3.4;
            let bands = 0.5 + 0.5 * sin(band) * cos(band * 0.37 + which * 9.0);
            let fine = cloud3(vec3f(at.x * 3.0, at.y * 26.0 + stir * 9.0, at.z * 3.0), 3);
            ground = mix(deep, pale * 0.8, bands * bands * (0.6 + 0.8 * fine)) * (0.5 + 0.9 * fine);
        } else {
            // Land and sea, with weather over them.
            let shape = cloud3(at * 2.1 + which * 70.0, 6);
            let rough = cloud3(at * 8.0 + 9.0, 4);
            land = smoothstep(0.47, 0.50, shape + (rough - 0.47) * 0.16);
            let sea = mix(vec3f(0.006, 0.030, 0.075), deep * 0.3, 0.4);
            let soil = mix(deep, pale * 0.42, smoothstep(0.35, 0.65, rough)) * (0.55 + 0.9 * smoothstep(0.48, 0.70, shape));
            ground = mix(sea, soil, land);
            ground = mix(ground, vec3f(0.62, 0.70, 0.78), smoothstep(0.80, 0.90, abs(at.y) + (rough - 0.47) * 0.35));
            let swirl = cloud3(at * 1.7 + 30.0, 3) * 2.2;
            let weather = smoothstep(0.50, 0.74, cloud3(at * vec3f(2.6, 4.4, 2.6) + swirl + which * 20.0, 5));
            ground = mix(ground, vec3f(0.80, 0.84, 0.88), weather * 0.82);
            wet = (1.0 - land) * (1.0 - weather);
        }
        let day = dot(normal, sun);
        let light = smoothstep(-0.06, 0.95, day);
        color = ground * light * mix(0.22, 1.35, awake);
        // The sun on the sea, and the red line between day and night.
        let shine = pow(max(0.0, dot(normal, normalize(sun + vec3f(0.0, 0.0, 1.0)))), 260.0) + 0.10 * pow(max(0.0, dot(normal, normalize(sun + vec3f(0.0, 0.0, 1.0)))), 40.0);
        color += vec3f(1.0, 0.86, 0.66) * shine * wet * 0.8 * awake;
        color += frame.warm.rgb * exp(-pow((day - 0.02) * 9.0, 2.0)) * 0.05 * awake;

        // At night one sees where something goes on.
        let night = smoothstep(0.06, -0.16, day);
        // Towns are points, in clusters, joined by thin roads.
        let country = smoothstep(0.50 - 0.16 * more.y, 0.74, cloud3(at * 3.4 + which * 30.0, 3));
        let lamp = noise3(at * 150.0);
        let towns = smoothstep(0.72 - 0.10 * more.y, 0.92, lamp) * country;
        let web = abs(noise3(at * 15.0 + 5.0) - 0.5);
        let roads = exp(-web * web * 9000.0) * smoothstep(0.45, 0.7, lamp) * country;
        let pulse = 0.7 + 0.3 * sin(frame.time * 1.6 + lamp * 50.0);
        let busy = towns * 2.6 + roads * 0.8 + country * country * 0.045;
        color += frame.warm.rgb * busy * night * z * (0.25 + 3.2 * more.y) * pulse * awake;

        // Air, thickest at the edge.
        let rim = pow(1.0 - z, 2.6);
        color += air * rim * (0.08 + 1.5 * smoothstep(-0.35, 0.7, day)) * mix(0.35, 1.15, awake);
        there = 1.0 - smoothstep(1.0 - soft, 1.0 + soft * 0.2, r);
        color *= there;
    }
    // Air beyond the edge.
    let over = max(r - 1.0, 0.0);
    let side = dot(p / max(r, 0.001), normalize(sun.xy));
    let glow = (exp(-over * 30.0) * 0.50 + exp(-over * 8.0) * 0.10) * smoothstep(-0.55, 0.9, side);
    color += air * glow * (1.0 - there) * mix(0.35, 1.15, awake);
    return vec4f(color, there);
}

// Its ring, before (`front`) or behind it: colour, and how much it hides.
fn ring(p: vec2f, more: vec4f, front: bool) -> vec4f {
    let which = more.x;
    let c = 0.94;
    let s = -0.34;
    let q = vec2f(p.x * c + p.y * s, (p.y * c - p.x * s) / 0.20);
    let r = length(q);
    let here = ((q.y >= 0.0) == front);
    if !here || r < 1.35 || r > 2.35 { return vec4f(0.0); }
    let grooves = noise(vec2f(r * 34.0, which * 9.0)) * 0.6 + noise(vec2f(r * 95.0, 4.0)) * 0.4;
    let body = smoothstep(1.35, 1.45, r) * smoothstep(2.35, 2.22, r) * (0.25 + 0.75 * grooves);
    let gap = smoothstep(0.0, 0.025, abs(r - 1.93) - 0.022);
    // The world's shadow lies across the part behind it, away from the sun.
    let away = vec2f(0.84, 0.54);
    let shade = smoothstep(0.86, 1.05, abs(dot(q, vec2f(-away.y, away.x)))) + step(dot(q, away), 0.0);
    let pale = 0.5 + 0.5 * cos(6.283 * (fract(which * 3.77) + 0.17 + vec3f(0.05, 0.18, 0.35)));
    let thick = body * gap * 0.85;
    return vec4f(mix(pale, vec3f(0.9, 0.82, 0.72), 0.5) * thick * 0.42 * min(shade + 0.04, 1.0) * mix(0.3, 1.0, more.z), thick);
}

// A star being born: a hot heart in a wheel of dust.
fn newborn(p: vec2f) -> vec4f {
    let t = frame.time;
    let q = vec2f(p.x * 0.96 - p.y * 0.28, (p.y * 0.96 + p.x * 0.28) / 0.34);
    let r = length(q);
    let turn = atan2(q.y, q.x);
    // Dust nearer the heart goes round faster.
    let arms = turn * 2.0 + log(r + 0.05) * 5.5 - t * 0.35;
    let place = vec2f(cos(turn - t * 0.18 / (r + 0.25)), sin(turn - t * 0.18 / (r + 0.25))) * (1.5 + r * 3.2);
    let dust = cloud(place + 5.0);
    let wheel = exp(-pow((r - 0.72) * 1.9, 2.0)) * (0.35 + 0.65 * (0.5 + 0.5 * cos(arms))) * smoothstep(0.22, 0.75, dust) * smoothstep(1.9, 1.2, r);
    let hot = mix(vec3f(1.0, 0.30, 0.10), vec3f(1.0, 0.78, 0.50), exp(-r * 1.6));
    let heart = length(p);
    let breath = 1.0 + 0.10 * sin(t * 1.4);
    var color = hot * wheel * 1.9;
    color += vec3f(1.0, 0.80, 0.56) * (9.0 * exp(-heart * heart * 260.0) + 0.75 * exp(-heart * 9.0)) * breath;
    color += frame.warm.rgb * exp(-heart * 3.0) * 0.30 * breath;
    // Two thin jets, as young stars have.
    let up = vec2f(-0.28, -0.96);
    let along = abs(dot(p, up));
    let beside = dot(p, vec2f(up.y, -up.x));
    color += vec3f(0.35, 0.62, 1.0) * exp(-pow(beside / (0.010 + along * 0.05), 2.0)) * exp(-along * 2.6) * smoothstep(0.02, 0.12, along) * 0.8;
    return vec4f(color * smoothstep(1.9, 1.3, max(heart, r * 0.8)), min(wheel * 0.5, 0.6));
}

// A picture as a beam of one colour draws it. `more`: how badly it is received, how much of its own
// colour it has, how strongly its edge glows.
fn channel(uv: vec2f, across: vec2f, down: vec2f, in: Point, d: f32, soft: f32, inside: f32) -> vec4f {
    let bad = in.more.x;
    let t = frame.time;
    // Badly received, lines lose their place, and the picture rolls.
    let line = floor(uv.y * 150.0);
    let slip = (noise(vec2f(line * 0.13, t * 23.0)) - 0.5) * 0.55 * bad * bad + (hash(vec2f(line, floor(t * 50.0))) - 0.5) * 0.05 * bad;
    let at = vec2f(uv.x + slip, fract(uv.y + bad * bad * 0.9));
    let own = textureSampleGrad(picture, smoothly, clamp(at, vec2f(0.0), vec2f(1.0)) * in.seen, across, down).rgb;
    let light = dot(own, vec3f(0.30, 0.52, 0.18));
    // Dim things still show: an eye sees more shades than a beam has.
    let beam = pow(light, 0.72);
    var color = mix(in.color.rgb * (beam * 1.55 + 0.012), own, in.more.y);
    let snow = hash3(vec3f(floor(uv * in.size.xy / 3.0), floor(t * 40.0) % 64.0) + 3.7);
    color = mix(color, in.color.rgb * snow * snow * 0.85, smoothstep(0.02, 0.75, bad) * step(abs(at.x - 0.5), 0.5));
    let edge = (1.0 - smoothstep(0.0, soft * 1.4, abs(d + soft) - soft * 0.5)) * inside;
    let far = max(d, 0.0) / max(in.turn.z, 1.0);
    let halo = in.color.rgb * 0.075 * pow(max(0.0, 1.0 - far), 3.0) * step(far, 1.0) * (1.0 - inside) * in.more.z;
    return vec4f(color * inside * in.turn.w + in.color.rgb * edge * 0.75 * in.more.z + halo, inside) * in.opacity;
}

@fragment
fn draw(in: Point) -> @location(0) vec4f {
    let half = in.size.xy * 0.5;
    let kind = in.size.w;
    let uv = in.local / in.size.xy + 0.5;
    let across = dpdx(uv) * in.seen;
    let down = dpdy(uv) * in.seen;
    let ink = textureSample(picture, smoothly, uv * in.seen);
    let radius = min(in.size.z, min(half.x, half.y));
    let d = box(in.local, half, radius);
    let soft = max(fwidth(d), 0.0001);
    let inside = 1.0 - smoothstep(-soft, soft * 0.5, d);

    if kind == INK {
        let shown = step(abs(uv.x - 0.5), 0.5) * step(abs(uv.y - 0.5), 0.5) * step(uv.x, 1.0 - in.more.x);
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

    if kind == WORLD {
        let p = in.local / half.x;
        let near = soft / half.x;
        let whole = world(p, near, in.more);
        var color = whole.rgb;
        var there = whole.a;
        if fract(in.more.x * 5.13) > 0.55 {
            let back = ring(p, in.more, false);
            color += back.rgb * (1.0 - there);
            there += back.a * (1.0 - there);
            let front = ring(p, in.more, true);
            color = color * (1.0 - front.a) + front.rgb;
            there = there + front.a * (1.0 - there);
        }
        return vec4f(color * in.turn.w, there) * in.opacity;
    }
    if kind == NEWBORN {
        return newborn(in.local / half.x) * vec4f(vec3f(in.turn.w), 1.0) * in.opacity;
    }

    if kind == MIRROR {
        // Stirred, and drawn out downwards the further from what it shows.
        let depth = 1.0 - uv.y;
        let deep = uv.y;
        let place = in.position.xy / frame.size.y;
        let stir = noise(vec2f(place.x * 60.0, place.y * 210.0 + frame.time * 1.3)) - 0.5;
        let push = rings(in.position.xy, 3.0, 0.42, 48.0);
        let at = vec2f(uv.x + stir * 0.022 + push.x * 0.012, depth + stir * 0.05 + push.y * 0.02);
        let far = max(box(in.local + vec2f(stir * 10.0, 0.0), half, 1.0), 0.0) / max(half.y * 0.10, 1.0);
        let shown = textureSampleLevel(picture, smoothly, clamp(at, vec2f(0.0), vec2f(1.0)) * in.seen, 3.0 + 2.5 * deep).rgb;
        let within = exp(-far * far * 1.6);
        let edge = exp(-abs(box(in.local + vec2f(stir * 16.0, stir * 30.0), half, 1.0)) / (half.y * 0.09));
        let ends = smoothstep(half.y + in.turn.z, half.y * 0.6, abs(in.local.y)) * smoothstep(half.x + in.turn.z, half.x * 0.9, abs(in.local.x));
        let puddle = 0.35 + 0.65 * smoothstep(0.38, 0.60, cloud(place * vec2f(3.0, 11.0)));
        let light = (shown * 1.1 + in.color.rgb * 0.045) * within + in.color.rgb * edge * 0.30;
        return vec4f(light * in.color.a * puddle * ends * (1.0 - 0.8 * clamp(deep, 0.0, 1.0)), 0.0) * in.opacity;
    }
    if kind == RAIN {
        let p = in.local / frame.size.y;
        let q = vec2f(p.x * 24.0 + p.y * 1.2, p.y * 1.25 - frame.time * 3.1);
        let column = floor(q.x);
        let y = q.y + hash(vec2f(column, 4.0)) * 17.0;
        let there = step(0.91, hash(vec2f(column, floor(y))));
        let thin = smoothstep(0.020, 0.0, abs(fract(q.x) - 0.5));
        let drop = there * thin * smoothstep(0.0, 0.7, fract(y)) * smoothstep(0.80, 0.72, fract(y));
        let air = textureSampleLevel(behind, smoothly, in.position.xy / frame.size, 0.0).rgb;
        return vec4f((air * 1.2 + vec3f(0.05, 0.055, 0.075)) * drop * 0.5 * in.opacity, 0.0);
    }
    if kind == CHANNEL {
        return channel(uv, across, down, in, d, soft, inside);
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
