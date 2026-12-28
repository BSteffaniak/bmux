//! [shader]
//! name = "pixelate"
//! version = "1"
//! description = "Shows the content in large square pixels, with as few colours as wanted"
//! author = "bmux"
//! license = "MPL-2.0"
//!
//! [[parameter]]
//! name = "pixel_size"
//! unit = "px"
//! type = "float"
//! min = 1.0
//! max = 16.0
//! step = 0.5
//! default = 3.0
//!
//! [[parameter]]
//! name = "levels"
//! about = "Steps of each colour; 0 keeps them all"
//! type = "int"
//! max = 32
//! default = 0
//!
//! [[parameter]]
//! name = "dither"
//! type = "bool"
//! default = true
//!
//! [[pass]]
//! source = "pixelate.wgsl"
//! reach = 50

fn effect(pixel: FxPixel) -> vec4<f32> {
    let size = max(params.pixel_size * min(frame.scale_factor, 3.0), 1.0);
    let place = floor(pixel.position / size);
    let start = place * size;
    var color = vec4<f32>(0.0);
    // Sixteen soft samples: strokes thinner than a pixel stay visible.
    for (var y = 0; y < 4; y++) {
        for (var x = 0; x < 4; x++) {
            let at = start + (vec2<f32>(f32(x), f32(y)) + 0.5) * size * 0.25;
            color += textureSampleLevel(composition, composition_sampler, at / pixel.size, 0.0);
        }
    }
    color /= 16.0;
    if params.levels > 1 {
        let steps = f32(params.levels - 1);
        let cell = vec2<u32>(place) & vec2<u32>(3u);
        // A 4x4 ordered dither, from the bits of the place.
        let mixed = cell.x ^ cell.y;
        let order = ((mixed & 1u) << 3u) | ((cell.y & 1u) << 2u) | (mixed & 2u) | ((cell.y & 2u) >> 1u);
        let threshold = select(0.5, (f32(order) + 0.5) / 16.0, params.dither != 0);
        color = vec4<f32>(floor(color.rgb * steps + threshold) / steps, color.a);
    }
    return color;
}
