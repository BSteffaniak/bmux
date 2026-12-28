// The average of what stood here over the last `burn_in_time` seconds.
fn effect(pixel: FxPixel) -> vec4<f32> {
    let now = textureSampleLevel(composition, composition_sampler, pixel.uv, 0.0);
    let before = textureSampleLevel(history, history_sampler, pixel.uv, 0.0);
    // A window that stood still for an hour did show this picture for an hour, but a step that
    // large would replace the whole average at the first key press.
    let step = min(frame.time_delta, 2.0);
    let keep = exp(-step / max(params.burn_in_time, 0.1));
    return vec4<f32>(mix(now.rgb, before.rgb, keep), 1.0);
}
