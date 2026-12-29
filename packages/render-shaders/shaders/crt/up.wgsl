// Doubles a texture with a round blur and adds the sharper one of that size.
fn effect(pixel: FxPixel) -> vec4<f32> {
    let texel = 1.0 / vec2<f32>(textureDimensions(source));
    let near = textureSampleLevel(sharper, sharper_sampler, pixel.uv, 0.0).rgb;
    // Four samples between texels weigh those around them 1, 2, 1 both ways.
    var light = textureSampleLevel(source, source_sampler, pixel.uv + texel * vec2<f32>(-0.5, -0.5), 0.0).rgb;
    light += textureSampleLevel(source, source_sampler, pixel.uv + texel * vec2<f32>(0.5, -0.5), 0.0).rgb;
    light += textureSampleLevel(source, source_sampler, pixel.uv + texel * vec2<f32>(-0.5, 0.5), 0.0).rgb;
    light += textureSampleLevel(source, source_sampler, pixel.uv + texel * 0.5, 0.0).rgb;
    return vec4<f32>(mix(light / 4.0, near, 0.35), 1.0);
}
