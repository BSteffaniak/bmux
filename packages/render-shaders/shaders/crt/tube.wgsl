// The tube itself: where each point of the glass looks at the picture, what the raster and the
// mask leave of it, and the light around it. Works in linear light.

fn raster_size() -> f32 {
    return max(params.line_height * frame.scale_factor, 2.0);
}

/// Where a point of the content is read. In low resolution, all of a dot reads its middle.
fn dot_uv(uv: vec2<f32>) -> vec2<f32> {
    if params.low_resolution == 0 {
        return uv;
    }
    let size = frame.target_size / raster_size();
    return (floor(uv * size) + 0.5) / size;
}

fn channel(uv: vec2<f32>, spread: vec2<f32>) -> vec3<f32> {
    // Four samples across the dot, so that thin strokes do not fall between two of them.
    if params.low_resolution != 0 {
        let step = raster_size() * 0.25 / frame.target_size;
        let a = textureSampleLevel(picture, picture_sampler, uv + spread + step, 0.0).rgb;
        let b = textureSampleLevel(picture, picture_sampler, uv + spread - step, 0.0).rgb;
        let c = textureSampleLevel(picture, picture_sampler, uv + spread + vec2<f32>(step.x, -step.y), 0.0).rgb;
        let d = textureSampleLevel(picture, picture_sampler, uv + spread + vec2<f32>(-step.x, step.y), 0.0).rgb;
        return fx_to_linear(a) * 0.25 + fx_to_linear(b) * 0.25 + fx_to_linear(c) * 0.25 + fx_to_linear(d) * 0.25;
    }
    return fx_to_linear(textureSampleLevel(picture, picture_sampler, uv + spread, 0.0).rgb);
}

/// The picture's light, and how opaque the window is there.
fn read_picture(uv: vec2<f32>) -> vec4<f32> {
    let from_middle = uv * 2.0 - 1.0;
    let spread = (from_middle * params.aberration * dot(from_middle, from_middle) * 0.5
        + vec2<f32>(params.rgb_shift, 0.0)) * frame.scale_factor / frame.target_size;
    let at = dot_uv(uv);
    if all(spread == vec2<f32>(0.0)) && params.low_resolution == 0 {
        let one = textureSampleLevel(picture, picture_sampler, uv, 0.0);
        return vec4<f32>(fx_to_linear(one.rgb), one.a);
    }
    let alpha = textureSampleLevel(picture, picture_sampler, uv, 0.0).a;
    if all(spread == vec2<f32>(0.0)) {
        return vec4<f32>(channel(at, spread), alpha);
    }
    return vec4<f32>(channel(at, spread).r, channel(at, vec2<f32>(0.0)).g, channel(at, -spread).b, alpha);
}

/// What the beam leaves dark between lines and dots. A bright line is wider than a dim one.
fn raster(uv: vec2<f32>, light: f32) -> vec3<f32> {
    if params.raster == RASTER_NONE || params.raster_strength == 0.0 {
        return vec3<f32>(1.0);
    }
    let place = fract(uv * frame.target_size / raster_size()) - 0.5;
    let width = mix(0.28, 0.5, clamp(light, 0.0, 1.0));
    let line = exp(-place.y * place.y / (2.0 * width * width));
    var drawn = vec3<f32>(line);
    if params.raster == RASTER_PIXELS {
        drawn *= exp(-place.x * place.x / (2.0 * width * width));
    } else if params.raster == RASTER_SUBPIXELS {
        let stripes = vec3<f32>(place.x + 0.333, place.x, place.x - 0.333);
        drawn *= exp(-stripes * stripes * 12.0) * 1.6;
    }
    // What the gaps take away, the lines give back in part.
    return mix(vec3<f32>(1.0), drawn, params.raster_strength) * (1.0 + 0.3 * params.raster_strength);
}

fn mask(position: vec2<f32>) -> vec3<f32> {
    if params.mask == MASK_NONE || params.mask_strength == 0.0 {
        return vec3<f32>(1.0);
    }
    var place = floor(position / (params.mask_size * frame.scale_factor));
    var gap = 1.0;
    if params.mask == MASK_SHADOW {
        // Rows of dots, every other one moved by half a triad.
        place.x += floor(place.y * 0.5) % 2.0 * 1.5;
    } else if params.mask == MASK_SLOT {
        let column = floor(place.x / 3.0) % 2.0;
        gap = select(1.0, 0.6, (place.y + column * 2.0) % 4.0 < 1.0);
    }
    let stripe = floor(place.x) % 3.0;
    let open = vec3<f32>(
        select(0.0, 1.0, stripe < 1.0),
        select(0.0, 1.0, stripe >= 1.0 && stripe < 2.0),
        select(0.0, 1.0, stripe >= 2.0),
    );
    return mix(vec3<f32>(1.0), open * gap * 1.8, params.mask_strength);
}

/// Sideways slide of a line, in parts of the width.
fn wobble(y: f32) -> f32 {
    if params.sync_wobble == 0.0 {
        return 0.0;
    }
    let slow = fx_noise(vec2<f32>(y * 6.0, frame.time * 1.3), 3.0) - 0.5;
    let line = fx_noise(vec2<f32>(y * frame.target_size.y / raster_size(), frame.time * 8.0), 5.0) - 0.5;
    return (slow * 1.4 + line * 0.6) * params.sync_wobble * frame.scale_factor / frame.target_size.x;
}

fn case_color(uv: vec2<f32>, position: vec2<f32>) -> vec3<f32> {
    if params.bezel == BEZEL_NONE {
        return vec3<f32>(0.0);
    }
    let outside = max(abs(uv - 0.5) - 0.5, vec2<f32>(0.0)) * frame.target_size;
    let distance = length(outside) / (24.0 * frame.scale_factor);
    var color = fx_to_linear(params.bezel_color.rgb);
    if params.bezel == BEZEL_PLASTIC {
        let grain = textureSampleLevel(plastic, plastic_sampler, position / (256.0 * frame.scale_factor), 0.0).rgb;
        color *= fx_to_linear(grain) * 2.0;
    }
    // The edge slopes towards the glass, and the picture shines on it.
    color *= mix(0.25, 1.0, smoothstep(0.0, 1.0, distance));
    let mirrored = clamp(1.0 - abs(1.0 - abs(uv)), vec2<f32>(0.0), vec2<f32>(1.0));
    let shine = textureSampleLevel(light, light_sampler, mirrored, 0.0).rgb;
    return color + shine * phosphor_tint(1.0) * 0.12 * params.glow * exp(-distance * 1.5);
}

fn phosphor_tint(amount: f32) -> vec3<f32> {
    return mix(vec3<f32>(1.0), fx_to_linear(params.phosphor_color.rgb), params.monochrome * amount);
}

fn effect(pixel: FxPixel) -> vec4<f32> {
    let glass = fx_warp(pixel.uv);
    let uv = vec2<f32>(glass.x + wobble(glass.y), glass.y);
    // How much of this point the picture covers: 1 inside, with a soft edge of about a pixel.
    let edge = (0.5 - abs(glass - 0.5)) * frame.target_size;
    let flat = params.curvature == 0.0 && params.zoom == 1.0
        && params.offset_x == 0.0 && params.offset_y == 0.0;
    let inside = select(clamp(min(edge.x, edge.y) + 0.5, 0.0, 1.0), 1.0, flat);

    // Beside the glass there is only the case.
    if inside == 0.0 {
        return vec4<f32>(fx_to_srgb(clamp(case_color(glass, pixel.position), vec3<f32>(0.0), vec3<f32>(1.0))), 1.0);
    }

    let read = read_picture(uv);
    var color = read.rgb;
    if params.burn_in > 0.0 {
        let ghost = fx_to_linear(textureSampleLevel(burned, burned_sampler, uv, 0.0).rgb);
        color = max(color, ghost * params.burn_in * 0.35);
    }
    color *= raster(uv, fx_luma(color));
    if params.glow > 0.0 {
        color += textureSampleLevel(light, light_sampler, uv, 0.0).rgb * params.glow;
    }

    // One phosphor shows only how bright a colour is. Its hottest spots come close to white.
    let grey = fx_luma(color);
    color = mix(vec3<f32>(grey), color, params.saturation);
    if params.monochrome > 0.0 {
        let tint = fx_to_linear(params.phosphor_color.rgb);
        let single = mix(tint * grey * 1.25, vec3<f32>(grey), smoothstep(0.7, 2.5, grey) * 0.5);
        color = mix(max(color, vec3<f32>(0.0)), single, params.monochrome);
        color += mix(vec3<f32>(0.5), tint, params.monochrome) * params.background_glow * 0.25;
    } else {
        color += params.background_glow * 0.125;
    }

    if params.sweep > 0.0 {
        let band = fract(uv.y - frame.time * 0.12);
        color *= 1.0 + params.sweep * 0.6 * smoothstep(0.75, 1.0, band);
        color += phosphor_tint(1.0) * params.sweep * 0.02 * smoothstep(0.85, 1.0, band);
    }
    if params.noise > 0.0 {
        // A new piece of the noise for every frame.
        let frame_bits = fx_random(u32(max(frame.frame, 0)));
        let shift = vec2<f32>(f32(frame_bits & 255u), f32((frame_bits >> 8u) & 255u));
        let place = (floor(pixel.position / frame.scale_factor) + shift) / 256.0;
        let grit = textureSampleLevel(grain, grain_sampler, place, 0.0).r - 0.5;
        color += phosphor_tint(1.0) * grit * params.noise * (0.05 + 0.35 * grey);
    }
    if params.flicker > 0.0 {
        color *= 1.0 + fx_flicker(3.0) * params.flicker * 0.5;
    }
    color *= mask(pixel.position);

    color = max(color, vec3<f32>(0.0)) * params.brightness;
    if params.contrast != 1.0 {
        color = pow(color, vec3<f32>(params.contrast));
    }
    if params.vignette > 0.0 {
        let corners = glass * (1.0 - glass);
        color *= mix(1.0, pow(clamp(corners.x * corners.y * 16.0, 0.0, 1.0), 0.35), params.vignette);
    }

    if inside < 1.0 {
        color = mix(case_color(glass, pixel.position), color, inside);
    }
    // A window behind the viewer: a soft patch of light at the upper left.
    if params.ambient > 0.0 {
        let patch_distance = length((pixel.uv - vec2<f32>(0.28, 0.2)) * vec2<f32>(1.0, 1.4));
        color += vec3<f32>(0.9, 0.95, 1.0) * params.ambient * 0.05
            * (0.4 + 0.6 * smoothstep(0.6, 0.0, patch_distance)) * inside;
    }

    return vec4<f32>(fx_to_srgb(clamp(color, vec3<f32>(0.0), vec3<f32>(1.0))), mix(1.0, read.a, inside));
}
