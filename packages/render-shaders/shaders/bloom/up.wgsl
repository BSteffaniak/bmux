// Doubles a texture with a round blur and adds the sharper one of that size.
fn effect(pixel: FxPixel) -> vec4<f32> {
    let texel = 1.0 / vec2<f32>(textureDimensions(source));
    var light = vec3<f32>(0.0);
    for (var y = -1; y <= 1; y++) {
        for (var x = -1; x <= 1; x++) {
            let weight = f32((2 - abs(x)) * (2 - abs(y)));
            let at = pixel.uv + texel * vec2<f32>(f32(x), f32(y));
            light += textureSampleLevel(source, source_sampler, at, 0.0).rgb * weight;
        }
    }
    let near = textureSampleLevel(sharper, sharper_sampler, pixel.uv, 0.0).rgb;
    return vec4<f32>(mix(light / 16.0, near, 0.35), 1.0);
}
