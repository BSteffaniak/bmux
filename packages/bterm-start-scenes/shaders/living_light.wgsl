// A cold night sky with an aurora, and one warm light in it.

// One curtain: a bright lower hem that wanders, and light rising from it in rays.
fn curtain(p: vec2f, hem: f32, reach: f32, folds: f32, drift: f32) -> f32 {
    let t = frame.time * 0.05;
    let sway = cloud(vec2f(p.x * 0.9 + drift, t + drift)) - 0.47;
    let ripple = sin(p.x * 2.3 + t * 5.0 + drift * 9.0) * 0.035;
    let above = hem + sway * 0.62 + ripple - p.y;
    // Rays follow the folds, so they lean and bunch up where the hem turns.
    let along = p.x * folds + sway * 5.0;
    let wide = noise(vec2f(along, t * 2.0 + drift));
    let fine = noise(vec2f(along * 5.3, t * 5.0 + drift));
    let rays = 0.12 + 1.25 * wide * wide * (0.45 + 0.85 * fine);
    let rise = smoothstep(-0.03, 0.035, above) * (exp(-max(above, 0.0) / reach) + 0.5 * exp(-max(above, 0.0) / (reach * 0.22)));
    return rise * rays;
}

// Dust in the light: a few specks a cell, drifting up.
fn motes(p: vec2f, scale: f32, speed: f32) -> f32 {
    let q = p * scale + vec2f(sin(frame.time * 0.11) * 0.4, frame.time * speed);
    let cell = floor(q);
    let at = vec2f(hash(cell + 3.1), hash(cell + 17.7)) * 0.7 + 0.15;
    let shine = pow(max(0.0, sin(frame.time * (0.3 + hash(cell)) + hash(cell + 5.0) * 6.28)), 3.0);
    let near = 1.0 - smoothstep(0.0, 0.035, distance(fract(q), at));
    return near * near * shine * step(0.62, hash(cell + 9.0));
}

// Where the sky ends and the water begins.
const HORIZON: f32 = 0.196;

// Stars, still and very far away.
fn stars(p: vec2f) -> vec3f {
    let grid = p * 95.0;
    let star = hash(floor(grid) + 0.5);
    let at = vec2f(0.5) + 0.25 * vec2f(fract(star * 37.0) - 0.5, fract(star * 53.0) - 0.5);
    let speck = 1.0 - smoothstep(0.0, 0.10 + 0.16 * fract(star * 91.0), distance(fract(grid), at));
    let twinkle = 0.7 + 0.3 * sin(frame.time * (0.6 + star) + star * 400.0);
    let bright = fract(star * 733.0) * step(0.972, star) * smoothstep(0.24, -0.35, p.y);
    return vec3f(0.42, 0.5, 0.6) * speck * twinkle * bright;
}

// How high the mountains stand over the horizon at `x`.
fn ridge(x: f32, rough: f32, tall: f32) -> f32 {
    let wide = noise(vec2f(x * rough, rough));
    let fine = noise(vec2f(x * rough * 4.1, rough + 3.0));
    let sharp = noise(vec2f(x * rough * 13.0, rough + 7.0));
    return tall * (0.25 + wide * 0.95 + fine * 0.28 + sharp * 0.07);
}

// All that is over the horizon.
fn heavens(at: vec2f, day: f32) -> vec3f {
    // A gust leans the curtains, more the higher they reach, and they wake near the pointer.
    let p = vec2f(at.x + frame.push.x * 0.16 * (HORIZON - at.y), at.y);
    let hand = at - (frame.pointer - frame.size * 0.5) / frame.size.y;
    let lit = day * (1.0 + 0.75 * exp(-dot(hand, hand) * 16.0) + 0.35 * min(abs(frame.push.x), 1.0));
    var color = frame.night.rgb * (0.55 + 0.9 * smoothstep(-0.5, HORIZON, p.y));
    let far = curtain(p * vec2f(0.8, 1.0) + vec2f(4.0, 0.0), -0.17, 0.30, 5.0, 2.7);
    let middle = curtain(p, -0.07, 0.22, 7.0, 0.0);
    let near = curtain(p * vec2f(1.25, 1.0) - vec2f(2.0, 0.0), 0.04, 0.12, 9.0, 5.1);
    color += lit * frame.high.rgb * far * 0.46;
    color += lit * mix(frame.low.rgb, frame.high.rgb, smoothstep(0.02, -0.44, p.y)) * middle * 0.74;
    color += lit * frame.low.rgb * near * 0.24;
    color += stars(at) * frame.dawn;

    // Air glows where it is thickest, and the mountains stand before it.
    let up = HORIZON - p.y;
    color += lit * mix(frame.low.rgb, frame.high.rgb, 0.55) * 0.050 * exp(-up * 13.0);
    let back = smoothstep(-0.0016, 0.0016, ridge(at.x + 7.0, 1.7, 0.120) - up);
    color = mix(color, frame.night.rgb * 1.5 + lit * frame.high.rgb * 0.018, back);
    let front = smoothstep(-0.0016, 0.0016, ridge(at.x + 2.0, 2.6, 0.062) - up);
    return mix(color, frame.night.rgb * 0.42, front);
}

@fragment
fn sky(in: Whole) -> @location(0) vec4f {
    let pixel = in.uv * frame.size;
    let lean = (frame.pointer / frame.size - 0.5) * vec2f(0.03, 0.012);
    let p = (pixel - frame.size * 0.5) / frame.size.y + lean * step(0.0, frame.pointer.x);
    let lamp = (pixel - frame.light) / frame.size.y;

    // The sky lights up from the lamp outwards.
    let lit = smoothstep(0.0, 0.9, frame.dawn * 2.4 - length(lamp) * 1.05);
    let deep = p.y - HORIZON;
    var color: vec3f;
    if deep < 0.0 {
        color = heavens(p, lit);
    } else {
        // Still water: what is above, drawn out downwards by ripples that lie flat and grow
        // finer towards the horizon.
        let near = deep / (deep + 0.10);
        let far = 1.0 / (deep + 0.035);
        let place = vec2f((p.x - lean.x) * far * 0.9, far * 1.9);
        let t = frame.time;
        let stir = noise(place * vec2f(1.0, 1.6) + vec2f(t * 0.10, t * 0.45))
            + 0.55 * noise(place * vec2f(2.7, 4.3) + vec2f(-t * 0.22, t * 0.8))
            + 0.30 * noise(place * vec2f(6.1, 9.7) + vec2f(t * 0.3, -t * 1.1)) - 0.92
            + 2.2 * dot(rings(pixel, 3.4, 0.30, 85.0), vec2f(0.4, 1.0)) * smoothstep(0.0, 0.03, deep);
        let seen = vec2f(p.x + stir * 0.020 * near, HORIZON - deep * 1.15 - 0.002 + stir * 0.13 * near);
        color = heavens(seen, lit) * mix(0.70, 0.36, near);
        // The lamp lies on it as a broken path, where ripples turn towards it.
        let path = exp(-lamp.x * lamp.x * mix(7.0, 15.0, near)) * smoothstep(-0.15, 0.60, stir);
        color += frame.warm.rgb * frame.warmth * path * mix(0.050, 0.030, near);
        color += lit * vec3f(0.003, 0.009, 0.014) * smoothstep(0.014, 0.0, deep);
        // It darkens towards the shore, where the words are.
        color *= 1.0 - 0.62 * smoothstep(0.10, 0.30, deep);
    }

    // The lamp: a tight heart in a wide breath of warm air.
    let breath = 1.0 + 0.05 * sin(frame.time * 0.8);
    let r = length(lamp * vec2f(0.72, 1.0));
    let air = 0.060 * exp(-r * r * 13.0) + 0.006 / (1.0 + r * r * 16.0);
    color += frame.warm.rgb * frame.warmth * breath * air * mix(1.0, 0.45, smoothstep(0.0, 0.12, deep));

    let dust = motes(p, 9.0, 0.10) + 0.6 * motes(p + 3.7, 16.0, 0.16);
    color += dust * lit * mix(frame.low.rgb * 0.4, frame.warm.rgb, smoothstep(0.75, 0.15, length(lamp))) * 0.7;

    // The corners stay dark, so the middle holds the eye.
    let edge = length(p * vec2f(0.75, 1.0));
    color *= 1.0 - 0.5 * smoothstep(0.38, 1.05, edge);
    return vec4f(max(color, vec3f(0.0)), 1.0);
}
