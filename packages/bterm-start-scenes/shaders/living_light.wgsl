// A cold night sky with an aurora, and one warm light in it.

// One curtain: a bright lower hem that wanders, and light rising from it in rays.
fn curtain(p: vec2f, hem: f32, reach: f32, folds: f32, drift: f32) -> f32 {
    let t = frame.time * 0.05;
    let sway = cloud(vec2f(p.x * 0.9 + drift, t + drift)) - 0.47;
    let ripple = sin(p.x * 2.3 + t * 5.0 + drift * 9.0) * 0.035;
    let above = hem + sway * 0.62 + ripple - p.y;
    // Rays follow the folds, so they lean and bunch up where the hem turns.
    let along = p.x * folds + sway * 5.0;
    let rays = 0.35 + 0.65 * noise(vec2f(along, t * 2.0 + drift)) * (0.55 + 0.9 * noise(vec2f(along * 3.7, t * 4.0)));
    let rise = smoothstep(-0.045, 0.05, above) * exp(-max(above, 0.0) / reach);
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

@fragment
fn sky(in: Whole) -> @location(0) vec4f {
    let pixel = in.uv * frame.size;
    let lean = (frame.pointer / frame.size - 0.5) * vec2f(0.05, 0.03);
    let p = (pixel - frame.size * 0.5) / frame.size.y + lean;
    let lamp = (pixel - frame.light) / frame.size.y;

    // Night: darkest above, the faintest glow where the ground would be.
    var color = frame.night.rgb * (0.55 + 0.75 * smoothstep(-0.5, 0.65, p.y));

    // The sky lights up from the lamp outwards.
    let lit = smoothstep(0.0, 0.9, frame.dawn * 2.4 - length(lamp) * 1.05);
    let far = curtain(p * vec2f(0.8, 1.0) + vec2f(4.0, 0.0), -0.08, 0.30, 5.0, 2.7);
    let middle = curtain(p, 0.02, 0.22, 7.0, 0.0);
    let near = curtain(p * vec2f(1.25, 1.0) - vec2f(2.0, 0.0), 0.16, 0.13, 9.0, 5.1);
    color += lit * frame.high.rgb * far * 0.55;
    color += lit * mix(frame.low.rgb, frame.high.rgb, smoothstep(0.05, -0.42, p.y)) * middle * 0.85;
    color += lit * frame.low.rgb * near * 0.38;

    // The lamp: a tight heart, and a wide breath of warm air low around it.
    let breath = 1.0 + 0.05 * sin(frame.time * 0.8);
    let r = length(lamp * vec2f(0.72, 1.0));
    color += frame.warm.rgb * frame.warmth * breath * (0.30 * exp(-r * r * 9.0) + 0.075 / (1.0 + r * r * 30.0));
    let pool = lamp - vec2f(0.0, 0.34);
    color += frame.warm.rgb * frame.warmth * 0.10 * exp(-pool.x * pool.x * 3.5 - pool.y * pool.y * 60.0);

    let dust = motes(p, 9.0, 0.10) + 0.6 * motes(p + 3.7, 16.0, 0.16);
    color += dust * lit * mix(frame.low.rgb, frame.warm.rgb, smoothstep(0.9, 0.1, length(lamp))) * 0.7;

    // The corners stay dark, so the middle holds the eye.
    let edge = length(p * vec2f(0.75, 1.0));
    color *= 1.0 - 0.55 * smoothstep(0.35, 1.05, edge);
    return vec4f(max(color, vec3f(0.0)), 1.0);
}
