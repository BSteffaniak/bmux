// How much brighter the phosphor still is than what is drawn now. Black where nothing changed,
// so that text which stands still is as sharp as without afterglow.
fn effect(pixel: FxPixel) -> vec4<f32> {
    let now = textureSampleLevel(composition, composition_sampler, pixel.uv, 0.0).rgb;
    let glowing = textureSampleLevel(source, source_sampler, pixel.uv, 0.0).rgb;
    return vec4<f32>(max(glowing - now, vec3<f32>(0.0)), 1.0);
}
