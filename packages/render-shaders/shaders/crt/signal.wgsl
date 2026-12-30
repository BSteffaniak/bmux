// What moves a line of the tube, worked out once for a line instead of for each of its pixels:
// its sideways slide in pixels, the brightness of the whole picture, and which piece of the noise
// this frame has.
fn slide(y: f32) -> f32 {
    if params.sync_wobble == 0.0 {
        return 0.0;
    }
    let lines = frame.target_size.y / max(params.line_height * frame.scale_factor, 2.0);
    let slow = fx_noise(vec2<f32>(y * 6.0, frame.time * 1.3), 3.0) - 0.5;
    let line = fx_noise(vec2<f32>(y * lines, frame.time * 8.0), 5.0) - 0.5;
    return (slow * 1.4 + line * 0.6) * params.sync_wobble * frame.scale_factor;
}

fn effect(pixel: FxPixel) -> vec4<f32> {
    var light = 1.0;
    if params.flicker > 0.0 {
        light = 1.0 + fx_flicker(3.0) * params.flicker * 0.5;
    }
    // A new piece of the noise for every frame.
    // The grain changes 30 times a second, however many frames there are.
    let bits = fx_random(u32(max(frame.time, 0.0) * 30.0 + 0.01));
    let piece = vec2<f32>(f32(bits & 255u), f32((bits >> 8u) & 255u)) / 256.0;
    return vec4<f32>(slide(pixel.uv.y), light, piece);
}
