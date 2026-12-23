// Textured quads, lit, clipped and biased on the CPU.

struct Vertex {
    @location(0) clip: vec4<f32>,
    @location(1) uv: vec2<f32>,
    @location(2) factor: vec3<f32>,
    @location(3) tag: u32,
    @location(4) repeats: u32,
}

struct Varying {
    @invariant @builtin(position) at: vec4<f32>,
    @location(0) uv: vec2<f32>,
    @location(1) @interpolate(flat) factor: vec3<f32>,
    @location(2) @interpolate(flat) tag: u32,
    @location(3) @interpolate(flat) repeats: u32,
}

@group(1) @binding(0) var texels: texture_2d<f32>;

@vertex fn vertex(vertex: Vertex) -> Varying {
    return Varying(vertex.clip, vertex.uv, vertex.factor, vertex.tag, vertex.repeats);
}

@fragment fn textured(in: Varying) -> Pixel {
    let size = vec2<f32>(textureDimensions(texels));
    let uv = select(clamp(in.uv, vec2<f32>(0.0), vec2<f32>(1.0)), fract(in.uv), in.repeats != 0u);
    // The nearest texel, found here rather than by a sampler, which may round its own way.
    let texel = textureLoad(texels, vec2<i32>(clamp(floor(uv * size), vec2<f32>(0.0), size - 1.0)), 0);
    if texel.a == 0.0 {
        discard;
    }
    return Pixel(kept(texel.rgb * in.factor), in.tag);
}
