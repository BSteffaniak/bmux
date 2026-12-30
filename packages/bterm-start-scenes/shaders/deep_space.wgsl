// Deep space: stars by the thousand, the dust between them, and the way one flies through it.
// The pointer has weight here: the light of the stars bends around it.

// Stars in one layer. When flying they are drawn out along the way.
fn field(p: vec2f, scale: f32, share: f32, rush: vec2f) -> vec3f {
    let q = p * scale;
    let cell = floor(q);
    var light = vec3f(0.0);
    let speed = length(rush);
    let way = rush / max(speed, 0.0001);
    let long = 1.0 + speed * 9.0;
    for (var y = -1; y <= 1; y++) {
        for (var x = -1; x <= 1; x++) {
            let at = cell + vec2f(f32(x), f32(y));
            let one = hash(at + scale);
            if one > share { continue; }
            let kind = one / share;
            let place = vec2f(hash(at + 3.7), hash(at + 8.3)) * 0.9 + 0.05;
            var d = q - at - place;
            let along = dot(d, way);
            d -= way * along * (1.0 - 1.0 / long);
            let size = 0.016 + 0.030 * pow(kind, 9.0);
            let r = length(d) / size;
            let twinkle = 0.78 + 0.22 * sin(frame.time * (0.8 + kind * 1.7) + kind * 90.0);
            let hue = mix(vec3f(1.0, 0.72, 0.50), vec3f(0.62, 0.78, 1.0), hash(at + 5.5));
            light += hue * exp(-r * r) * (0.25 + 2.6 * pow(kind, 6.0)) * twinkle / sqrt(long);
        }
    }
    return light;
}

@fragment
fn sky(in: Whole) -> @location(0) vec4f {
    let pixel = in.uv * frame.size;
    var p = (pixel - frame.size * 0.5) / frame.size.y;

    // Weight bends light: around the pointer, and in the rings that touches send out.
    let hand = p - (frame.pointer - frame.size * 0.5) / frame.size.y;
    let pull = 0.0009 * smoothstep(0.0, 0.05, length(hand)) / (dot(hand, hand) + 0.012);
    p -= normalize(hand + vec2f(0.00001)) * pull * frame.dawn;
    p += rings(pixel, 1.0, 0.55, 42.0) * 0.022;

    // Going in, everything rushes out from the middle.
    let rush = frame.push + p * frame.dive * 6.0;

    let far = p + frame.view.xy * 0.03;
    // The river of dust: warped twice, with dark lanes in it.
    let tilt = mat2x2f(0.88, 0.47, -0.47, 0.88) * far;
    let warp = vec2f(cloud(tilt * 1.7 + 3.0), cloud(tilt * 1.7 + 9.0)) - 0.47;
    let gas = cloud(tilt * vec2f(1.3, 2.4) + warp * 2.4 + 20.0);
    let lanes = cloud(tilt * vec2f(2.6, 5.0) + warp * 3.6 + 40.0);
    let river = exp(-pow(tilt.y * 2.1 + warp.x * 0.9, 2.0));
    let thick = river * smoothstep(0.26, 0.80, gas);
    var color = frame.night.rgb * (0.7 + 0.5 * river);
    color += mix(frame.high.rgb, frame.low.rgb, smoothstep(0.35, 0.70, cloud(tilt * 1.9 + 60.0))) * thick * thick * 0.42;
    color += vec3f(0.95, 0.30, 0.16) * pow(thick, 4.0) * 0.20;
    color *= 1.0 - 0.75 * river * smoothstep(0.40, 0.62, lanes);

    color += field(p + frame.view.xy * 0.05, 34.0, 0.34 + 0.4 * river, rush * 0.4) * 0.35;
    color += field(p + frame.view.xy * 0.11, 15.0, 0.34, rush * 0.8) * 0.85;
    color += field(p + frame.view.xy * 0.24, 6.0, 0.26, rush * 1.5) * 1.2;

    // It comes out of the dark from where the light is.
    let lit = smoothstep(0.0, 0.8, frame.dawn * 2.3 - distance(pixel, frame.light) / frame.size.y);
    color *= lit;
    let edge = length(p * vec2f(0.7, 1.0));
    color *= 1.0 - 0.45 * smoothstep(0.35, 1.0, edge);
    // Behind the words it is calmer.
    color *= 1.0 - 0.45 * frame.view.w * exp(-pow((p.x + 0.55) * 2.6, 2.0) - pow((p.y - 0.02) * 3.2, 2.0));
    return vec4f(max(color, vec3f(0.0)), 1.0);
}
