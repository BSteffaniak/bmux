// What an old monitor shows where nothing else is: a signal, drawn line after line by its beam.

// `view`: how much goes on, and what the signal keeps within: below the list, left of the picture
// and over the last line, in heights from the middle.
const LINES = 17;

// How high the signal stands in line `at` over `x`, both around the middle.
fn signal(x: f32, at: f32) -> f32 {
    let t = frame.time;
    let busy = frame.view.x;
    let middle = exp(-pow(x * 1.55 + 0.22 * sin(at * 1.7), 2.0) * 2.4);
    let q = vec2f(x * 7.0 + at * 3.1, at * 0.83 + t * (0.10 + 0.22 * busy));
    let peaks = noise(q);
    let fine = noise(vec2f(x * 26.0 - at * 5.0, at + t * 0.5));
    var high = middle * (peaks * peaks * 0.20 + fine * 0.028) * (0.55 + 0.75 * busy);
    high += fine * 0.0022;
    return high;
}

@fragment
fn sky(in: Whole) -> @location(0) vec4f {
    let pixel = in.uv * frame.size;
    let p = (pixel - frame.size * 0.5) / frame.size.y;
    // The glass is never quite dark.
    var color = frame.night.rgb * (0.6 + 1.3 * exp(-dot(p, p) * 1.8));
    let push = rings(pixel, 1.0, 0.55, 42.0);
    let hand = (frame.pointer - pixel) / frame.size.y;
    let pull = exp(-hand.x * hand.x * 46.0) * exp(-hand.y * hand.y * 9.0) * 0.045;
    let wide = frame.size.x / frame.size.y;
    let whole = frame.view.z > 5.0;
    let middle = select((frame.view.z - wide * 0.5) * 0.5, 0.0, whole);
    let x = (p.x - middle) / min(wide * 0.62, 0.9);
    let room = clamp((frame.view.w - frame.view.y - 0.03) / 0.44, 0.0, 1.0);
    let step = 0.0012;
    // The nearest line first; whatever lies behind a line is hidden by it.
    let clear = (1.0 - smoothstep(frame.view.z - 0.10, frame.view.z + 0.03, p.x)) * smoothstep(frame.view.y, frame.view.y + 0.05, p.y) * smoothstep(0.12, 0.35, room);
    for (var i = 0; i < LINES; i++) {
        let at = f32(i);
        let base = frame.view.w - at * 0.0205 * room;
        let lift = pull + push.y * 0.030;
        let here = signal(x, at) * room + lift;
        let next = signal(x + step, at) * room + lift;
        let slope = (next - here) / (step * min(wide * 0.62, 0.9));
        let off = (p.y - (base - here)) / sqrt(1.0 + slope * slope);
        let thin = 1.1 / frame.size.y + 0.0006;
        let beam = exp(-off * off / (thin * thin)) + 0.10 * exp(-abs(off) * 190.0);
        let deep = 1.0 - at / f32(LINES);
        color += frame.low.rgb * beam * (0.20 + 0.80 * deep) * (0.40 + 7.0 * here) * frame.dawn * clear;
        if off > 0.0 { break; }
    }
    return vec4f(color * (1.0 - frame.dive), 1.0);
}
