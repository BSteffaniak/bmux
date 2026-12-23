// Shared by every shader that draws a scene.

struct View {
    // Camera space to clip space: x = right * scale.x + depth * scale.y, y = up * scale.z + depth * scale.w.
    scale: vec4<f32>,
    // Clip depth: near.x - depth * near.y, which is 1 on the near plane and 0 on the far one.
    near: vec4<f32>,
    // The unit direction toward the light in camera space, and the ambient level.
    toward: vec4<f32>,
    light: vec4<f32>,
    // Samples across and down the target, and samples per pixel of the view.
    target_size: vec2<f32>,
    samples: vec2<f32>,
}

@group(0) @binding(0) var<uniform> view: View;

struct Pixel {
    @location(0) color: vec4<f32>,
    @location(1) tag: u32,
}

// A colour as the target keeps it, halves rounded up as on the CPU: lights multiply what is kept,
// so a step too many here would show as several.
fn kept(color: vec3<f32>) -> vec4<f32> {
    return vec4<f32>(floor(color * 255.0 + 0.5) / 255.0, 1.0);
}

const BAYER = array<u32, 16>(0, 8, 2, 10, 12, 4, 14, 6, 3, 11, 1, 9, 15, 7, 13, 5);

// Whether the screen door of `coverage` leaves the sample at `at` out.
fn left_out(at: vec4<f32>, coverage: f32) -> bool {
    let cell = vec2<u32>(at.xy) & vec2<u32>(3u);
    var levels = BAYER;
    return coverage < 1.0 && (f32(levels[cell.y * 4u + cell.x]) + 0.5) / 16.0 >= coverage;
}
