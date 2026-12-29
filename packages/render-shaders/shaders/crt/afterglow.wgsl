// Phosphor goes on glowing after the beam has passed: each point keeps the brighter of what is
// drawn now and what is left of what was there. At half size: only light that fades is seen
// from here, the picture itself comes from the composition.
fn effect(pixel: FxPixel) -> vec4<f32> {
    let now = textureSampleLevel(composition, composition_sampler, pixel.uv, 0.0);
    let before = textureSampleLevel(history, history_sampler, pixel.uv, 0.0);
    // `persistence` is the time until a tenth of the light is left.
    let left = pow(0.1, frame.time_delta * 1000.0 / max(params.persistence, 1.0));
    // What is taken away besides is more than half of an 8-bit step, or the last trace of light
    // would stand for ever. With it, all is gone after less than three times `persistence`.
    let rest = max(before.rgb * left - 0.002, vec3<f32>(0.0));
    return vec4<f32>(max(now.rgb, rest), now.a);
}
