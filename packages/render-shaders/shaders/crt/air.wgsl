// What moves on the tube, over the picture that `glass.wgsl` drew once: noise, flicker, a band of
// light, and lines that slide or shake; and what comes after those, up to the target's values. It
// runs for every frame, so it does no more than that.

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

/// The target's value for `light` after the contrast, in one step instead of two. The darkest
/// tones, up to 10 of 255, are a curve close to sRGB's straight line there.
fn finish(light: vec3<f32>) -> vec3<f32> {
    let root = pow(clamp(light, vec3<f32>(0.0), vec3<f32>(1.0)), vec3<f32>(params.contrast / 2.4));
    return select(1.055 * root - 0.055, root * root * 4.95, root < vec3<f32>(0.0904));
}

/// The kept picture between its pixels. A cubic curve (Catmull-Rom) keeps text as sharp as it is
/// on them; the four corners, which hardly count, are left out.
fn sharp(position: vec2<f32>, size: vec2<f32>) -> vec4<f32> {
    let middle = floor(position - 0.5) + 0.5;
    let f = position - middle;
    let before = f * (-0.5 + f * (1.0 - 0.5 * f));
    let after = f * f * (-0.5 + 0.5 * f);
    let second = f * (0.5 + f * (2.0 - 1.5 * f));
    let between = 1.0 - before - after;
    // One read for the two in the middle.
    let at = (middle + second / between) / size;
    let low = (middle - 1.0) / size;
    let high = (middle + 2.0) / size;
    var sum = textureSampleLevel(glass, glass_sampler, at, 0.0) * (between.x * between.y)
        + textureSampleLevel(glass, glass_sampler, vec2<f32>(low.x, at.y), 0.0) * (before.x * between.y)
        + textureSampleLevel(glass, glass_sampler, vec2<f32>(high.x, at.y), 0.0) * (after.x * between.y);
    var weight = (between.x + before.x + after.x) * between.y;
    // A wobble moves lines only sideways.
    if params.jitter != 0.0 {
        sum += textureSampleLevel(glass, glass_sampler, vec2<f32>(at.x, low.y), 0.0) * (between.x * before.y)
            + textureSampleLevel(glass, glass_sampler, vec2<f32>(at.x, high.y), 0.0) * (between.x * after.y);
        weight += between.x * (before.y + after.y);
    }
    return clamp(sum / weight, vec4<f32>(0.0), vec4<f32>(1.0));
}

fn effect(pixel: FxPixel) -> vec4<f32> {
    let uv = fx_warp(pixel.uv);
    let edge = (0.5 - abs(uv - 0.5)) * frame.target_size;
    let flat = params.curvature == 0.0 && params.zoom == 1.0
        && params.offset_x == 0.0 && params.offset_y == 0.0;
    let inside = select(clamp(min(edge.x, edge.y) + 0.5, 0.0, 1.0), 1.0, flat);
    var bright = 1.0;
    if params.mask != MASK_NONE {
        // What a mask darkens is still white where the light is strong enough.
        bright = 1.0 / max(1.0 - params.mask_strength, 0.25);
    }
    var shown = textureLoad(glass, vec2<i32>(pixel.position), 0);
    if inside == 0.0 {
        return vec4<f32>(fx_to_srgb(shown.rgb * shown.rgb * bright), 1.0);
    }

    let line = textureSampleLevel(signal, signal_sampler, vec2<f32>(0.5, uv.y), 0.0);
    if params.sync_wobble != 0.0 || params.jitter != 0.0 {
        // The picture slides behind the edge of the case, which stays where it is.
        let shake = (fx_jitter(vec2<f32>(0.0), params.jitter, 20.0, 0.0) * frame.target_size
            + vec2<f32>(line.x, 0.0)) * params.zoom;
        let room = max(edge - 1.0, vec2<f32>(0.0));
        let bent = pixel.position + clamp(shake, -room, room);
        shown = sharp(bent, pixel.size);
    }
    var color = shown.rgb * shown.rgb * bright;

    let phosphor = textureLoad(tone, vec2<i32>(1, 0), 0);
    if params.sweep > 0.0 {
        let band = fract(uv.y - frame.time * 0.12);
        let light = params.sweep * 0.02 * smoothstep(0.85, 1.0, band);
        color = color * (1.0 + params.sweep * 0.6 * smoothstep(0.75, 1.0, band)) + phosphor.rgb * light;
    }
    if params.noise > 0.0 {
        let place = floor(pixel.position / frame.scale_factor) / 256.0 + line.zw;
        let grit = textureSampleLevel(grain, grain_sampler, place, 0.0).r - 0.5;
        // As much as the light there, which has the vignette already; and less in dark corners.
        let grey = dot(color, vec3<f32>(0.2126, 0.7152, 0.0722)) * phosphor.a;
        let corner = uv * (1.0 - uv);
        let dark = 0.05 * (1.0 - params.vignette * max(1.0 - 40.0 * corner.x * corner.y, 0.0));
        color += phosphor.rgb * (grit * params.noise * params.brightness * (dark + 0.35 * grey));
    }
    color *= line.y * inside;
    if params.mask != MASK_NONE {
        color *= mask(pixel.position);
    }
    if inside < 1.0 {
        let still = textureLoad(glass, vec2<i32>(pixel.position), 0).rgb;
        color += still * still * bright * (1.0 - inside);
    }
    if params.ambient > 0.0 {
        // A window behind the viewer: a soft patch of light at the upper left.
        let patch_distance = length((pixel.uv - vec2<f32>(0.28, 0.2)) * vec2<f32>(1.0, 1.4));
        color += vec3<f32>(0.9, 0.95, 1.0) * params.ambient * 0.05
            * (0.4 + 0.6 * smoothstep(0.6, 0.0, patch_distance)) * inside;
    }
    return vec4<f32>(finish(color), shown.a);
}
