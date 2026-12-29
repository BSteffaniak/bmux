fn effect(pixel: FxPixel) -> vec4<f32> {
    let color = textureSampleLevel(composition, composition_sampler, pixel.uv, 0.0);
    let at = pixel.uv * frame.target_size / (128.0 * params.grain);
    // Two sizes of fibres, the larger ones lying across.
    let fine = textureSampleLevel(fibres, fibres_sampler, at, 0.0).r;
    let long = textureSampleLevel(fibres, fibres_sampler, at * vec2<f32>(0.2, 0.7), 0.0).g;
    let relief = (fine * 0.6 + long * 0.4 - 0.5) * params.roughness;
    return vec4<f32>(clamp(color.rgb + relief * color.a, vec3<f32>(0.0), vec3<f32>(color.a)), color.a);
}
