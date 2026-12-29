// What of the tube stands still: where each point of the glass looks at the picture, what the
// raster leaves of it, and the light around it. Works in linear light. `air.wgsl` draws what
// moves over this and finishes it. While nothing moves, this is the whole tube.

/// Whether `air.wgsl` follows, as the manifest's `when` has it.
fn moves() -> bool {
    return params.noise != 0.0 || params.flicker != 0.0 || params.jitter != 0.0
        || params.sync_wobble != 0.0 || params.sweep != 0.0;
}

/// The brightest light `air.wgsl` gets from here. It gets the square root of it, which takes
/// less work than the target's values and keeps dark tones apart as well as they do.
fn headroom() -> f32 {
    return select(1.0, 1.0 / max(1.0 - params.mask_strength, 0.25), params.mask != MASK_NONE);
}

/// Where a point of the glass looks at the picture: the manifest's warps without the jitter,
/// which bends this picture instead of making it anew.
fn still_warp(uv: vec2<f32>) -> vec2<f32> {
    let placed = fx_scale_offset(uv, params.zoom, params.offset_x, params.offset_y);
    return fx_barrel(placed, params.curvature);
}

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

/// Light of the picture there. `gone` is what still glows of what was there before.
fn channel(uv: vec2<f32>, gone: vec3<f32>) -> vec3<f32> {
    // Four samples across the dot, so that thin strokes do not fall between two of them.
    if params.low_resolution != 0 {
        let step = raster_size() * 0.25 / frame.target_size;
        let a = textureSampleLevel(composition, composition_sampler, uv + step, 0.0).rgb;
        let b = textureSampleLevel(composition, composition_sampler, uv - step, 0.0).rgb;
        let c = textureSampleLevel(composition, composition_sampler, uv + vec2<f32>(step.x, -step.y), 0.0).rgb;
        let d = textureSampleLevel(composition, composition_sampler, uv + vec2<f32>(-step.x, step.y), 0.0).rgb;
        return (fx_to_linear_fast(a + gone) + fx_to_linear_fast(b + gone)
            + fx_to_linear_fast(c + gone) + fx_to_linear_fast(d + gone)) * 0.25;
    }
    return fx_to_linear_fast(textureSampleLevel(composition, composition_sampler, uv, 0.0).rgb + gone);
}

/// The picture's light, and how opaque the window is there.
fn read_picture(uv: vec2<f32>) -> vec4<f32> {
    let at = dot_uv(uv);
    var gone = vec3<f32>(0.0);
    if params.persistence > 0.0 {
        gone = textureSampleLevel(fading, fading_sampler, at, 0.0).rgb;
    }
    if params.aberration == 0.0 && params.rgb_shift == 0.0 {
        let one = textureSampleLevel(composition, composition_sampler, uv, 0.0);
        if params.low_resolution == 0 {
            return vec4<f32>(fx_to_linear_fast(one.rgb + gone), one.a);
        }
        return vec4<f32>(channel(at, gone), one.a);
    }
    let from_middle = uv * 2.0 - 1.0;
    let spread = (from_middle * params.aberration * dot(from_middle, from_middle) * 0.5
        + vec2<f32>(params.rgb_shift, 0.0)) * frame.scale_factor / frame.target_size;
    if params.low_resolution == 0 {
        let middle = textureSampleLevel(composition, composition_sampler, uv, 0.0);
        let red = textureSampleLevel(composition, composition_sampler, uv + spread, 0.0).r;
        let blue = textureSampleLevel(composition, composition_sampler, uv - spread, 0.0).b;
        return vec4<f32>(fx_to_linear_fast(vec3<f32>(red, middle.g, blue) + gone), middle.a);
    }
    let alpha = textureSampleLevel(composition, composition_sampler, uv, 0.0).a;
    return vec4<f32>(channel(at + spread, gone).r, channel(at, gone).g, channel(at - spread, gone).b, alpha);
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
    let uv = still_warp(pixel.uv);
    // How much of this point the picture covers: 1 inside, with a soft edge of about a pixel.
    let edge = (0.5 - abs(uv - 0.5)) * frame.target_size;
    let flat = params.curvature == 0.0 && params.zoom == 1.0
        && params.offset_x == 0.0 && params.offset_y == 0.0;
    let inside = select(clamp(min(edge.x, edge.y) + 0.5, 0.0, 1.0), 1.0, flat);

    // Beside the glass there is only the case.
    if inside == 0.0 {
        let color = clamp(case_color(uv, pixel.position), vec3<f32>(0.0), vec3<f32>(1.0));
        if moves() {
            return vec4<f32>(sqrt(color / headroom()), 1.0);
        }
        return vec4<f32>(fx_to_srgb(color), 1.0);
    }

    let read = read_picture(uv);
    var color = read.rgb;
    if params.burn_in > 0.0 {
        let ghost = fx_to_linear_fast(textureSampleLevel(burned, burned_sampler, uv, 0.0).rgb);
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
        let tint = textureLoad(tone, vec2<i32>(0, 0), 0).rgb;
        let single = mix(tint * grey * 1.25, vec3<f32>(grey), smoothstep(0.7, 2.5, grey) * 0.5);
        color = mix(max(color, vec3<f32>(0.0)), single, params.monochrome);
        color += mix(vec3<f32>(0.5), tint, params.monochrome) * params.background_glow * 0.25;
    } else {
        color += params.background_glow * 0.125;
    }

    color = max(color, vec3<f32>(0.0)) * params.brightness;
    var corners = 1.0;
    if params.vignette > 0.0 {
        let place = uv * (1.0 - uv);
        corners = mix(1.0, pow(clamp(place.x * place.y * 16.0, 0.0, 1.0), 0.35), params.vignette);
    }
    let alpha = mix(1.0, read.a, inside);
    if moves() {
        color *= corners;
        if inside < 1.0 {
            color = mix(case_color(uv, pixel.position), color, inside);
        }
        return vec4<f32>(sqrt(clamp(color / headroom(), vec3<f32>(0.0), vec3<f32>(1.0))), alpha);
    }

    color *= mask(pixel.position);
    if params.contrast != 1.0 {
        color = pow(color, vec3<f32>(params.contrast));
    }
    color *= corners;
    if inside < 1.0 {
        color = mix(case_color(uv, pixel.position), color, inside);
    }
    // A window behind the viewer: a soft patch of light at the upper left.
    if params.ambient > 0.0 {
        let patch_distance = length((pixel.uv - vec2<f32>(0.28, 0.2)) * vec2<f32>(1.0, 1.4));
        color += vec3<f32>(0.9, 0.95, 1.0) * params.ambient * 0.05
            * (0.4 + 0.6 * smoothstep(0.6, 0.0, patch_distance)) * inside;
    }
    return vec4<f32>(fx_to_srgb(clamp(color, vec3<f32>(0.0), vec3<f32>(1.0))), alpha);
}
