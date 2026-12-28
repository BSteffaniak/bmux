// Halves a texture: four soft samples around the middle one.
fn effect(pixel: FxPixel) -> vec4<f32> {
    let texel = 1.0 / vec2<f32>(textureDimensions(source));
    var light = textureSampleLevel(source, source_sampler, pixel.uv, 0.0).rgb * 4.0;
    light += textureSampleLevel(source, source_sampler, pixel.uv + texel * vec2<f32>(-1.0, -1.0), 0.0).rgb;
    light += textureSampleLevel(source, source_sampler, pixel.uv + texel * vec2<f32>(1.0, -1.0), 0.0).rgb;
    light += textureSampleLevel(source, source_sampler, pixel.uv + texel * vec2<f32>(-1.0, 1.0), 0.0).rgb;
    light += textureSampleLevel(source, source_sampler, pixel.uv + texel, 0.0).rgb;
    return vec4<f32>(light / 8.0, 1.0);
}
