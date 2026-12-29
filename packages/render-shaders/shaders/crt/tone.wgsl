// The phosphor's colour as light, worked out once instead of for each pixel: as it is, and as far
// as the picture is drawn in it. The second one's alpha makes the light of a pixel in it grey.
fn effect(pixel: FxPixel) -> vec4<f32> {
    let phosphor = fx_to_linear(params.phosphor_color.rgb);
    if pixel.position.x < 1.0 {
        return vec4<f32>(phosphor, 1.0);
    }
    let grey = mix(1.0, 1.0 / max(1.25 * fx_luma(phosphor), 0.05), params.monochrome);
    return vec4<f32>(mix(vec3<f32>(1.0), phosphor, params.monochrome), grey / max(params.brightness, 0.01));
}
