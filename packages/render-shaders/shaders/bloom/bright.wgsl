// Half size, in linear light, without what is too dark to glow.
fn effect(pixel: FxPixel) -> vec4<f32> {
    let light = fx_to_linear(textureSampleLevel(composition, composition_sampler, pixel.uv, 0.0).rgb);
    let low = params.threshold * params.threshold;
    return vec4<f32>(light * smoothstep(low * 0.5, low * 1.5 + 0.001, fx_luma(light)), 1.0);
}
