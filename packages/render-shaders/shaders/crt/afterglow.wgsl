// Phosphor goes on glowing after the beam has passed: each point keeps the brighter of what is
// drawn now and what is left of what was there.
fn effect(pixel: FxPixel) -> vec4<f32> {
    let now = textureSampleLevel(composition, composition_sampler, pixel.uv, 0.0);
    let before = textureSampleLevel(history, history_sampler, pixel.uv, 0.0);
    // `persistence` is the time until a tenth of the light is left.
    let left = pow(0.1, frame.time_delta * 1000.0 / max(params.persistence, 1.0));
    // Half floats would leave a last trace of light standing for ever.
    let rest = max(before.rgb * left - 0.002, vec3<f32>(0.0));
    return vec4<f32>(max(now.rgb, rest), now.a);
}
