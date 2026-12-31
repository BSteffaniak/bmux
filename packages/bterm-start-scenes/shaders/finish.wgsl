// Light spreads, then the picture is graded as film would be.
@group(1) @binding(0) var source: texture_2d<f32>;
@group(1) @binding(1) var smoothly: sampler;
@group(2) @binding(0) var bloom: texture_2d<f32>;

fn four(uv: vec2f, reach: f32) -> vec3f {
    let step = reach / vec2f(textureDimensions(source));
    return (
        textureSampleLevel(source, smoothly, uv + step * vec2f(-1.0, -1.0), 0.0).rgb
        + textureSampleLevel(source, smoothly, uv + step * vec2f(1.0, -1.0), 0.0).rgb
        + textureSampleLevel(source, smoothly, uv + step * vec2f(-1.0, 1.0), 0.0).rgb
        + textureSampleLevel(source, smoothly, uv + step * vec2f(1.0, 1.0), 0.0).rgb
    ) * 0.25;
}

// Only what is brighter than white paper spreads.
@fragment
fn bright(in: Whole) -> @location(0) vec4f {
    let color = min(four(in.uv, 1.0), vec3f(12.0));
    let light = max(color.r, max(color.g, color.b));
    return vec4f(color * smoothstep(0.95, 2.2, light), 1.0);
}

@fragment
fn shrink(in: Whole) -> @location(0) vec4f {
    return vec4f(four(in.uv, 1.0) * 0.5 + textureSampleLevel(source, smoothly, in.uv, 0.0).rgb * 0.5, 1.0);
}

@fragment
fn spread(in: Whole) -> @location(0) vec4f {
    return vec4f(four(in.uv, 0.75), 1.0);
}

@fragment
fn copy(in: Whole) -> @location(0) vec4f {
    return textureSampleLevel(source, smoothly, in.uv, 0.0);
}

// Keeps colours as they are up to a light grey, and lets brighter ones roll off to white.
fn film(color: vec3f) -> vec3f {
    let peak = max(color.r, max(color.g, color.b));
    let knee = 0.72;
    if peak <= knee {
        return color;
    }
    let over = peak - knee;
    let shown = knee + (1.0 - knee) * over / (over + (1.0 - knee));
    let white = smoothstep(1.0, 9.0, peak);
    return mix(color * shown / peak, vec3f(shown), white * 0.8);
}

// The scene as an old monitor shows it: behind curved glass, in lines, in a housing of its own.
// `tube_at` in `retro_glass.rs` finds the same place for the pointer.
fn monitor(uv: vec2f) -> vec3f {
    let old = frame.tube.x;
    let warm = frame.tube.y;
    let short = min(frame.size.x, frame.size.y);
    let border = short * 0.040 * old;
    let half = frame.size * 0.5 - border;
    let q = (uv - 0.5) * frame.size / half;
    let c = q * (1.0 + vec2f(0.030, 0.042) * q.yx * q.yx * old);
    let radius = short * 0.075 * old;
    let d = box(c * half, half, radius);

    // It warms up: a point, a line, then the whole picture.
    let wide = smoothstep(0.0, 0.32, warm);
    let tall = max(smoothstep(0.26, 0.72, warm), 0.004);
    let seen = vec2f(c.x / max(wide, 0.004), c.y / tall);
    let hot = (1.0 - smoothstep(0.30, 0.95, warm)) * old;
    let at = seen * 0.5 + 0.5;
    let within = step(abs(seen.x), 1.0) * step(abs(seen.y), 1.0);

    // Its three beams never quite meet at the edges.
    let apart = c * dot(c, c) * 0.00055 * old;
    var color = vec3f(
        textureSampleLevel(source, smoothly, at + apart, 0.0).r,
        textureSampleLevel(source, smoothly, at, 0.0).g,
        textureSampleLevel(source, smoothly, at - apart, 0.0).b,
    );
    let around = textureSampleLevel(bloom, smoothly, at, 0.0).rgb;
    color = (color + frame.warm.rgb * hot * (0.35 + 5.0 * exp(-seen.y * seen.y * 3.0) * (1.0 - tall))) * within;

    // Lines, wider where they are brighter. The beam draws them on the glass, so they bend with it.
    let down = c.y * 0.5 + 0.5;
    let rows = max(3.0, round(frame.size.y / 440.0));
    let row = 0.5 + 0.5 * cos(down * half.y * 2.0 / rows * 6.2832);
    let bright = clamp(max(color.r, max(color.g, color.b)), 0.0, 1.0);
    color *= mix(1.0, mix(0.62 + 0.52 * row, 0.86 + 0.18 * row, bright), old);
    // A slow, faint wave of brightness goes down, as cameras see it.
    let wave = fract(down - frame.time * 0.085);
    color *= 1.0 + old * 0.07 * exp(-wave * 7.0);
    color *= 1.0 - old * 0.34 * smoothstep(0.45, 1.75, dot(c, c));
    color += around * (0.20 + 0.24 * old) * within * (1.0 - frame.dive);

    if old <= 0.0 { return color; }
    let edge = 1.0 - smoothstep(-1.5, 0.5, d);
    // A window behind whoever sits here, seen in the glass; it moves with the head.
    let head = clamp(frame.pointer / frame.size - 0.5, vec2f(-0.5), vec2f(0.5));
    var pane = (c - vec2f(-0.56, -0.60) + head * vec2f(0.10, 0.08)) * vec2f(frame.size.x / frame.size.y, 1.0);
    pane.x += pane.y * 0.28;
    let frames = smoothstep(0.0, 0.05, abs(pane.x) - 0.012) * smoothstep(0.0, 0.05, abs(pane.y) - 0.012);
    let shape = smoothstep(0.05, -0.05, box(pane, vec2f(0.24, 0.20), 0.03)) * frames;
    let shine = vec3f(0.42, 0.55, 0.72) * (shape * 0.011 + 0.010 * smoothstep(0.7, 2.0, dot(c, c)));
    color = (color + shine * old) * edge;

    // The housing: dull and dark, lit by what is shown.
    let out = max(d, 0.0);
    let near = clamp(c, vec2f(-1.0), vec2f(1.0));
    let mirrored = (near * 2.0 - c) * 0.93 * vec2f(wide, tall) ;
    let lit = textureSampleLevel(bloom, smoothly, mirrored * 0.5 + 0.5, 0.0).rgb;
    let grain = 0.85 + 0.3 * noise(uv * frame.size * 0.45);
    let lip = exp(-out / max(border * 0.22, 1.0));
    var shell = vec3f(0.0085, 0.0080, 0.0078) * grain * (1.35 - 0.9 * uv.y);
    shell += lit * (0.30 * lip + 0.05) * smoothstep(0.0, 0.5, warm);
    shell += frame.warm.rgb * 0.010 * lip * smoothstep(0.3, 1.0, warm);
    shell *= smoothstep(-1.0, border * 0.10 + 1.0, d);
    // The light that says it is on.
    let lamp = distance(uv * frame.size, frame.size - vec2f(border * 2.6, border * 0.46)) / max(border * 0.085, 0.5);
    shell += frame.warm.rgb * (3.2 * smoothstep(1.2, 0.7, lamp) + 0.10 * exp(-lamp * 0.35)) * smoothstep(0.0, 0.1, warm);
    return color + shell * (1.0 - edge) * old;
}

@fragment
fn grade(in: Whole) -> @location(0) vec4f {
    let still = 1.0 - frame.dive;
    var color: vec3f;
    if frame.tube.x > 0.0 {
        color = monitor(in.uv);
    } else {
        color = textureSampleLevel(source, smoothly, in.uv, 0.0).rgb;
        color += textureSampleLevel(bloom, smoothly, in.uv, 0.0).rgb * 0.20 * still;
    }
    color = film(color);
    // Grain hides the steps between dark shades, which eight bits cannot hide.
    let pixel = floor(in.uv * frame.size);
    let moment = floor(frame.time * 24.0) * 0.618;
    let grain = hash(pixel + moment) + hash(pixel + moment + 31.7) - 1.0;
    let encoded = pow(max(color, vec3f(0.0)), vec3f(1.0 / 2.2));
    let shown = encoded + grain * (0.0035 + 0.009 * still * (1.0 - encoded));
    return vec4f(pow(max(shown, vec3f(0.0)), vec3f(2.2)), 1.0);
}
