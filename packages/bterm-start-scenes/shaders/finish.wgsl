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
    return vec4f(color * smoothstep(0.55, 1.6, light), 1.0);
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

@fragment
fn grade(in: Whole) -> @location(0) vec4f {
    let still = 1.0 - frame.dive;
    var color = textureSampleLevel(source, smoothly, in.uv, 0.0).rgb;
    color += textureSampleLevel(bloom, smoothly, in.uv, 0.0).rgb * 0.42 * still;
    color = film(color);
    // Grain hides the steps between dark shades, which eight bits cannot hide.
    let pixel = floor(in.uv * frame.size);
    let moment = floor(frame.time * 24.0) * 0.618;
    let grain = hash(pixel + moment) + hash(pixel + moment + 31.7) - 1.0;
    let encoded = pow(max(color, vec3f(0.0)), vec3f(1.0 / 2.2));
    let shown = encoded + grain * (0.0035 + 0.009 * still * (1.0 - encoded));
    return vec4f(pow(max(shown, vec3f(0.0)), vec3f(2.2)), 1.0);
}
