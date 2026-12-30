// A street between towers on a wet night. Lengths are in heights of the window; `view`: where the
// eye is beside and above the middle of the street, how far down it, and half the street's width.

const EYE = 1.7;      // the eye's distance, as sprites have it
const ROAD = 0.47;    // how far the road lies below the eye
const BLOCK = 1.25;   // from one tower to the next

const PINK = vec3f(1.0, 0.09, 0.42);
const TEAL = vec3f(0.03, 0.62, 0.78);
const VIOLET = vec3f(0.36, 0.14, 1.0);
const AMBER = vec3f(1.0, 0.42, 0.11);

fn neon(which: f32) -> vec3f {
    if which < 0.32 { return PINK; }
    if which < 0.62 { return TEAL; }
    if which < 0.82 { return VIOLET; }
    return AMBER;
}

// The air: what light there is far down the street, and in the clouds over it.
fn air(p: vec2f) -> vec3f {
    let low = exp(-abs(p.y + 0.02) * 4.2);
    let middle = exp(-p.x * p.x * 3.2);
    let drift = cloud(vec2f(p.x * 1.6 + frame.time * 0.012, p.y * 3.4));
    var color = mix(frame.night.rgb, frame.high.rgb * 0.30, low);
    color += PINK * 0.24 * low * middle * (0.6 + 0.8 * drift);
    color += AMBER * 0.16 * exp(-dot(p, p) * 26.0);
    color += frame.high.rgb * 0.13 * smoothstep(0.42, 0.75, drift) * smoothstep(0.1, -0.5, p.y);
    return color * (0.25 + 0.75 * frame.dawn);
}

// A wall of windows at `at`; `fine` is how much of the detail one can still see from there.
fn wall(at: vec2f, which: f32, fine: f32, lit: f32) -> vec3f {
    let kind = fract(which * 17.3);
    let cell = mix(vec2f(0.030, 0.046), vec2f(0.072, 0.030), step(0.55, kind));
    let q = at / cell;
    let id = floor(q);
    let f = fract(q) - 0.5;
    let chance = hash(id + floor(which * 91.0));
    // Somebody comes home, somebody goes to bed.
    let turn = hash(id + 7.0 + floor(frame.time * 0.11 + chance * 9.0));
    let on = step(0.80 - 0.10 * kind, chance) * step(0.10, turn);
    let pane = smoothstep(0.42, 0.34, abs(f.x)) * smoothstep(0.36, 0.28, abs(f.y));
    let tone = mix(vec3f(1.0, 0.56, 0.24), mix(vec3f(0.32, 0.70, 1.0), neon(fract(chance * 9.0)), 0.35), step(0.68, fract(chance * 37.0)));
    let bright = fract(chance * 71.0);
    let glow = on * tone * (0.05 + 0.62 * bright * bright * bright) * (0.75 + 0.25 * f.y);
    let mean = tone * 0.026;
    // Floors, and what the wall itself catches of the street.
    let floors = 0.75 + 0.25 * smoothstep(0.40, 0.47, abs(f.y));
    let up = exp(-max(ROAD - at.y, 0.0) * 1.5);
    let stone = (frame.high.rgb * 0.045 + neon(fract(which * 5.1)) * 0.050 * up) * mix(1.0, floors, fine);
    return stone + mix(mean, glow * pane, fine) * lit * 1.15;
}

// What a look from the eye along `p` meets, the nearest first; `mirrored`, the street as it stands
// in the wet road.
fn street(p: vec2f, mirrored: bool) -> vec3f {
    let side = select(-1.0, 1.0, p.x >= 0.0);
    let half = frame.view.w;
    let passed = floor(frame.view.z / BLOCK);
    let haze = air(vec2f(p.x, select(p.y, -p.y, mirrored)));
    for (var i = 0; i < 13; i++) {
        let block = passed + f32(i);
        let key = vec2f(block, side * 3.0 + 11.0);
        let which = hash(key);
        let tall = 0.75 + 2.6 * hash(key + 5.0) * hash(key + 5.0) + 0.05 * f32(i);
        let back = half * (1.0 + 0.34 * hash(key + 9.0));
        let near = (block * BLOCK - frame.view.z) / EYE + 1.0;
        let far = near + BLOCK * 0.86 / EYE;
        // The end of it that faces here, then the side along the street.
        var w = max(near, 0.02);
        var x = p.x * w + frame.view.x;
        var along = false;
        if side * x < back || near < 0.02 {
            w = (back - side * frame.view.x) / max(abs(p.x), 0.0001);
            along = true;
            if w > far || w < near { continue; }
        }
        var y = p.y * w + frame.view.y;
        if mirrored { y = 2.0 * ROAD - y; }
        if y < -tall || y > ROAD + 0.01 { continue; }
        let place = select(vec2f(side * (p.x * w + frame.view.x) - back, y), vec2f((w - near) * EYE, y), along);
        let fine = smoothstep(5.2, 1.6, w);
        // Its light came on when the street's did, the nearest first.
        let lit = smoothstep(0.0, 0.25, frame.dawn * 1.5 - f32(i) * 0.09 - which * 0.12);
        // Windows answer the hand.
        let hand = p - (frame.pointer - frame.size * 0.5) / frame.size.y;
        let near_hand = 1.0 + 1.6 * exp(-dot(hand, hand) * 30.0);
        var color = wall(place, which, fine, lit * near_hand) * select(0.75, 1.0, along);
        // Lines of light: along a roof, down an edge.
        let tube = neon(fract(which * 23.0));
        let thin = 0.0016 + 0.0013 * w;
        let roof = abs(y + tall - 0.02);
        let edge = select(abs(place.x - 0.03), abs(place.x - 0.02), along);
        let has = step(0.62, fract(which * 13.0));
        let line = select(edge, roof, fract(which * 41.0) > 0.5);
        let hum = 0.88 + 0.12 * sin(frame.time * 31.0 * fract(which * 3.0)) * step(0.8, fract(which * 7.0));
        color += tube * has * lit * hum * (1.7 * smoothstep(thin * 1.5, thin * 0.5, line) + 0.10 * exp(-line * 26.0)) * smoothstep(0.55, 1.25, w);
        // Shops at its foot: a sign, and light through the glass below it.
        let bay = floor(place.x / 0.21);
        let across = fract(place.x / 0.21) - 0.5;
        let open = step(0.35, hash(vec2f(bay, which * 60.0)));
        let down = (y - ROAD + 0.17) / 0.17;
        let front = smoothstep(-0.02, 0.05, down);
        let tone = neon(fract(which * 31.0 + bay * 0.37));
        let sign = smoothstep(0.10, 0.14, down) * smoothstep(0.30, 0.26, down) * smoothstep(0.43, 0.38, abs(across));
        let posts = smoothstep(0.010, 0.022, abs(fract(across * 3.0 + 0.5) - 0.5));
        let glass = smoothstep(0.38, 0.44, down) * smoothstep(0.46, 0.40, abs(across)) * posts;
        let inside = mix(vec3f(1.0, 0.60, 0.30), tone, 0.35) * (0.07 + 0.20 * exp(-across * across * 9.0) * (1.2 - down));
        color = mix(color, (tone * sign * 0.75 + inside * glass) * open * lit + tone * 0.012, front);
        let thick = 1.0 - exp(-max(w - 0.8, 0.0) * 0.27 * mix(1.0, 0.55, smoothstep(0.0, -1.6, y)));
        return mix(color, haze, thick);
    }
    return haze;
}

// Lights that fly over the street, some towards here and some away.
fn traffic(p: vec2f) -> vec3f {
    var color = vec3f(0.0);
    for (var i = 0; i < 7; i++) {
        let n = f32(i);
        let to = select(-1.0, 1.0, i % 2 == 0);
        let round = frame.time * (0.055 + 0.016 * hash(vec2f(n, 3.0))) + hash(vec2f(n, 8.0));
        let way = select(fract(round), 1.0 - fract(round), to > 0.0);
        let w = 1.0 + way * way * 9.0;
        let at = vec2f(to * 0.34 * frame.view.w + 0.1 * sin(n * 5.0), -0.36 - 0.16 * hash(vec2f(n, 1.0))) - frame.view.xy;
        let off = (p - at / w) * w;
        let pair = min(length(off - vec2f(0.022, 0.0)), length(off + vec2f(0.022, 0.0)));
        let tone = select(vec3f(1.0, 0.10, 0.06), vec3f(0.85, 0.92, 1.0), to > 0.0);
        let shown = smoothstep(0.0, 0.06, way) * smoothstep(1.0, 0.8, way) * exp(-w * 0.12);
        color += tone * shown * (2.4 * exp(-pair * pair * 26000.0) + 0.16 * exp(-pair * 34.0));
    }
    return color * frame.dawn;
}

fn rain(p: vec2f, scale: f32, speed: f32) -> f32 {
    let q = vec2f(p.x * scale + p.y * scale * 0.05, p.y * scale * 0.055 - frame.time * speed);
    let column = floor(q.x);
    let y = q.y + hash(vec2f(column, scale)) * 13.0;
    let there = step(0.80, hash(vec2f(column, floor(y) + scale)));
    return there * smoothstep(0.5, 0.36, abs(fract(q.x) - 0.5) + 0.33) * smoothstep(0.0, 0.5, fract(y)) * smoothstep(0.62, 0.5, fract(y));
}

@fragment
fn sky(in: Whole) -> @location(0) vec4f {
    let pixel = in.uv * frame.size;
    let p = (pixel - frame.size * 0.5) / frame.size.y;
    let below = p.y * 1.0;
    let road = (ROAD - frame.view.y) / max(below, 0.0001);
    var color = vec3f(0.0);
    let reach = (frame.view.w - sign(p.x) * frame.view.x) * 0.98 / max(abs(p.x), 0.0001);
    if below > 0.0 && road < reach * 1.36 {
        // The road, wet: rough stone, and puddles that hold the street upside down.
        let at = vec2f(p.x * road + frame.view.x, (road - 1.0) * EYE + frame.view.z);
        let calm = smoothstep(0.40, 0.62, cloud(at * vec2f(2.6, 1.3) + 3.0));
        // Too far away to see its grain, it is only rough.
        let seen = smoothstep(6.0, 1.2, road);
        let grit = vec2f(noise(at * vec2f(30.0, 9.0)), noise(at * vec2f(24.0, 7.0) + 20.0)) - 0.5;
        let push = rings(pixel, 3.0, 0.42, 48.0);
        // Rain on it.
        let drop = floor(at * 7.0);
        let beat = fract(frame.time * 0.9 + hash(drop) * 7.0);
        let away = fract(at * 7.0) - 0.5 - 0.5 * (vec2f(hash(drop + 2.0), hash(drop + 4.0)) - 0.5);
        let ring = exp(-pow((length(away) - beat * 0.34) * 34.0, 2.0)) * (1.0 - beat);
        let shake = grit * mix(0.020, 0.0030, calm) * (0.25 + 0.75 * seen) + push * 0.012 + ring * 0.006 * smoothstep(5.0, 1.4, road);
        // Rough water draws lights out downwards.
        var held = street(p + vec2f(shake.x, shake.y * 3.0), true) * 0.5;
        held += street(p + vec2f(-shake.x * 0.7, abs(shake.y) * 6.0 + 0.012), true) * 0.3;
        held += street(p + vec2f(shake.x * 0.4, abs(shake.x) * 9.0 + 0.03), true) * 0.2;
        let flat = 1.0 - clamp(p.y * 1.5, 0.0, 0.75);
        color = held * mix(0.42, 0.95, calm) * flat + frame.night.rgb * 0.7;
        // The line down its middle.
        let line = smoothstep(0.016, 0.010, abs(at.x)) * step(0.45, fract(at.y * 1.4));
        color += vec3f(0.55, 0.62, 0.72) * line * 0.045 * frame.dawn;
        let thick = 1.0 - exp(-max(road - 0.8, 0.0) * 0.20);
        color = mix(color, air(vec2f(p.x, -p.y)), thick * 0.8);
    } else {
        color = street(p, false) + traffic(p);
    }
    let wet = rain(p, 46.0, 1.5) * 0.5 + rain(p + 3.0, 84.0, 1.1) * 0.35;
    color += (air(vec2f(p.x, 0.0)) * 0.8 + 0.03) * wet * 0.55 * frame.dawn;
    return vec4f(color * (1.0 - frame.dive), 1.0);
}
