// What the program's effects find in `resolve.wgsl`, put in at its declarations.

struct Pixel {
    at: vec2<u32>,
    // 0 to 255.
    color: vec3<f32>,
    // 0 where nothing was drawn.
    depth: f32,
    tag: u32,
    ray: vec3<f32>,
}

// The eye, and the view's right, up and forward; where each effect's data starts; the data.
@group(0) @binding(6) var<storage, read> effect_words: array<vec4<f32>>;
@group(0) @binding(7) var tags: texture_2d<u32>;

fn eye() -> vec3<f32> {
    return effect_words[0].xyz;
}

fn view_size() -> vec2<u32> {
    return settings.size;
}

fn within(at: vec2<u32>) -> vec2<u32> {
    return min(at, settings.size - 1u);
}

fn scene_color(at: vec2<u32>) -> vec3<f32> {
    return rounded(textureLoad(colors, within(at), 0).rgb * 255.0);
}

fn scene_depth(at: vec2<u32>) -> f32 {
    let stored = textureLoad(depths, within(at), 0);
    return select(0.0, 1.0 / (stored * settings.depth.x + settings.depth.y), stored > 0.0);
}

fn scene_tag(at: vec2<u32>) -> u32 {
    return textureLoad(tags, within(at), 0).r;
}

fn seen(offset: vec3<f32>) -> vec3<f32> {
    let depth = dot(offset, effect_words[3].xyz);
    let across = vec2<f32>(dot(offset, effect_words[1].xyz), dot(offset, effect_words[2].xyz));
    return vec3<f32>((across / depth - settings.rays.yw) / settings.rays.xz, depth);
}

fn effect_ray(at: vec2<f32>) -> vec3<f32> {
    let across = ray(at);
    return effect_words[3].xyz + effect_words[1].xyz * across.x + effect_words[2].xyz * across.y;
}
