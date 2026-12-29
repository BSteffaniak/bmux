// The picture at half size, in linear light.
fn effect(pixel: FxPixel) -> vec4<f32> {
    let color = textureSampleLevel(source, source_sampler, pixel.uv, 0.0).rgb;
    return vec4<f32>(fx_to_linear_fast(color), 1.0);
}
