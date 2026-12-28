fn effect(pixel: FxPixel) -> vec4<f32> {
    let color = textureSampleLevel(composition, composition_sampler, pixel.uv, 0.0);
    let glow = textureSampleLevel(light, light_sampler, pixel.uv, 0.0).rgb * params.strength;
    // Screened, so that white text does not clip.
    let sum = 1.0 - (1.0 - fx_to_linear(color.rgb)) * (1.0 - clamp(glow, vec3<f32>(0.0), vec3<f32>(1.0)));
    return vec4<f32>(fx_to_srgb(sum), color.a);
}
