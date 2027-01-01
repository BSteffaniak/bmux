//! A small label over the window's picture, such as the zoom while it changes. It is laid over
//! what the window shows last of all, so neither shaders nor a stretched output bend it, and
//! nothing of it exists until the first one shows.
use crate::text::{BitmapFormat, TextError, TextRasterizer, TextStyle};
use bmux_tui::text_width::display_width;

/// What a label says and where.
#[derive(Clone, Debug, PartialEq)]
pub struct Label {
    pub text: String,
    /// A line in small letters below.
    pub note: Option<String>,
    /// A text cursor after this many bytes of `text`.
    pub caret: Option<usize>,
    /// The middle of it, in pixels of the window. It is kept inside the window.
    pub middle: [f32; 2],
    /// One is opaque.
    pub opacity: f32,
}

/// What decides a label's pixels.
#[derive(Clone, Debug, PartialEq)]
struct Look {
    text: String,
    note: Option<String>,
    caret: Option<usize>,
    pixels: f32,
    colors: [[u8; 3]; 2],
}

/// A label as straight sRGB with alpha.
struct Picture {
    size: [u32; 2],
    texels: Vec<u8>,
}

impl Picture {
    fn mix(&mut self, x: i64, y: i64, color: [u8; 3], amount: f32) {
        let [width, height] = self.size.map(i64::from);
        if amount <= 0.0 || !(0..width).contains(&x) || !(0..height).contains(&y) {
            return;
        }
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // Inside the picture.
        let at = ((y * width + x) * 4) as usize;
        for (texel, value) in self.texels[at..at + 3].iter_mut().zip(color) {
            *texel = mixed(*texel, value, amount);
        }
    }

    /// `text` with its baseline at `y`, from `x` on, each character in cells of `advance`.
    fn write(
        &mut self,
        raster: &mut TextRasterizer,
        text: &str,
        [mut x, y]: [f32; 2],
        (pixels, advance): (f32, f32),
        color: [u8; 3],
    ) -> Result<(), TextError> {
        for letter in text.chars() {
            let mut bytes = [0; 4];
            let letter = letter.encode_utf8(&mut bytes);
            let columns = u16::try_from(display_width(letter)).unwrap_or(1);
            let cell = raster.rasterize_cell(letter, columns, TextStyle::default(), pixels)?;
            for glyph in &cell.glyphs {
                #[allow(clippy::cast_possible_truncation)] // Inside a small picture.
                let [left, top] = [
                    (x + glyph.x).round() as i64 + i64::from(glyph.left),
                    (y + glyph.y).round() as i64 - i64::from(glyph.top),
                ];
                for row in 0..glyph.height {
                    for column in 0..glyph.width {
                        let at = (row * glyph.width + column) as usize;
                        let (color, cover) = match glyph.format {
                            BitmapFormat::Mask => (color, glyph.pixels[at]),
                            BitmapFormat::Rgba => {
                                let texel = &glyph.pixels[at * 4..at * 4 + 4];
                                ([texel[0], texel[1], texel[2]], texel[3])
                            }
                        };
                        self.mix(
                            left + i64::from(column),
                            top + i64::from(row),
                            color,
                            f32::from(cover) / 255.0,
                        );
                    }
                }
            }
            x += advance * f32::from(columns);
        }
        Ok(())
    }
}

fn mixed(from: u8, to: u8, amount: f32) -> u8 {
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // Between two bytes.
    let value = (f32::from(to) - f32::from(from))
        .mul_add(amount, f32::from(from))
        .round() as u8;
    value
}

/// The note's letters, against the text's.
const NOTE: f32 = 0.8;

impl Look {
    fn draw(&self, raster: &mut TextRasterizer) -> Result<Picture, TextError> {
        let [ground, ink] = self.colors;
        let faint: [u8; 3] = std::array::from_fn(|index| mixed(ground[index], ink[index], 0.7));
        let edge: [u8; 3] = std::array::from_fn(|index| mixed(ground[index], ink[index], 0.3));
        let line = raster.metrics(self.pixels)?;
        let height = line.ascent + line.descent;
        #[allow(clippy::cast_precision_loss)] // A few letters.
        let width = |text: &str, scale: f32| display_width(text) as f32 * line.advance * scale;
        let note = self.note.as_deref().unwrap_or_default();
        let inner = width(&self.text, 1.0).max(width(note, NOTE));
        let pad = [line.advance * 1.25, height * 0.35];
        let rows = if note.is_empty() {
            1.0
        } else {
            1.0 + NOTE * 1.15
        };
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // A small picture.
        let size = [
            (inner + 2.0 * pad[0]).ceil().clamp(1.0, 4096.0) as u32,
            (height * rows + 2.0 * pad[1]).ceil().clamp(1.0, 4096.0) as u32,
        ];
        let mut picture = Picture {
            size,
            texels: Vec::with_capacity(size[0] as usize * size[1] as usize * 4),
        };
        // A box with round corners and an edge of one pixel.
        #[allow(clippy::cast_precision_loss)] // A small picture.
        let half = size.map(|side| side as f32 / 2.0);
        let radius = (height * 0.35).min(half[1]);
        let border = (self.pixels / 14.0).max(1.0);
        for y in 0..size[1] {
            for x in 0..size[0] {
                #[allow(clippy::cast_precision_loss)] // A small picture.
                let from = [
                    ((x as f32 + 0.5 - half[0]).abs() - half[0] + radius).max(0.0),
                    ((y as f32 + 0.5 - half[1]).abs() - half[1] + radius).max(0.0),
                ];
                let outside = from[0].hypot(from[1]) - radius;
                let cover = (0.5 - outside).clamp(0.0, 1.0);
                let rim = (outside + border + 0.5).clamp(0.0, 1.0);
                for index in 0..3 {
                    picture.texels.push(mixed(ground[index], edge[index], rim));
                }
                picture.texels.push(mixed(0, 245, cover));
            }
        }
        let left = half[0] - width(&self.text, 1.0) / 2.0;
        let baseline = pad[1] + line.ascent;
        let letters = (self.pixels, line.advance);
        picture.write(raster, &self.text, [left, baseline], letters, ink)?;
        if let Some(caret) = self.caret {
            let before = self.text.get(..caret).unwrap_or(&self.text);
            let x = left + width(before, 1.0);
            #[allow(clippy::cast_possible_truncation)] // Inside a small picture.
            let [from, to] = [pad[1], pad[1] + height].map(|y| y.round() as i64);
            #[allow(clippy::cast_possible_truncation)]
            for x in x.round() as i64..(x + border).round() as i64 {
                for y in from..to {
                    picture.mix(x, y, ink, 1.0);
                }
            }
        }
        picture.write(
            raster,
            note,
            [
                half[0] - width(note, NOTE) / 2.0,
                (line.ascent * NOTE).mul_add(1.0, pad[1] + height * (1.0 + 0.15 * NOTE)),
            ],
            (self.pixels * NOTE, line.advance * NOTE),
            faint,
        )?;
        Ok(picture)
    }
}

/// The label as the window's surface shows it.
pub(crate) struct Overlay {
    pipeline: wgpu::RenderPipeline,
    layout: wgpu::BindGroupLayout,
    uniform: wgpu::Buffer,
    shown: Option<Shown>,
}

struct Shown {
    look: Look,
    size: [u32; 2],
    bind: wgpu::BindGroup,
    place: Place,
}

#[repr(C)]
#[derive(Clone, Copy, PartialEq, bytemuck::Pod, bytemuck::Zeroable)]
struct Place {
    /// Left, top, right and bottom in clip space.
    corners: [f32; 4],
    /// The picture's size in pixels.
    size: [f32; 2],
    opacity: f32,
    padding: f32,
}

impl Overlay {
    pub(crate) fn new(
        device: &wgpu::Device,
        cache: Option<&wgpu::PipelineCache>,
        format: wgpu::TextureFormat,
    ) -> Self {
        let entry = |binding, visibility, ty| wgpu::BindGroupLayoutEntry {
            binding,
            visibility,
            ty,
            count: None,
        };
        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("label"),
            entries: &[
                entry(
                    0,
                    wgpu::ShaderStages::FRAGMENT,
                    wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: false },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                ),
                entry(
                    1,
                    wgpu::ShaderStages::VERTEX_FRAGMENT,
                    wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                ),
            ],
        });
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("label"),
            source: wgpu::ShaderSource::Wgsl(SHADER.into()),
        });
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: None,
            bind_group_layouts: &[Some(&layout)],
            immediate_size: 0,
        });
        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("label"),
            layout: Some(&pipeline_layout),
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: Some("vs"),
                compilation_options: Default::default(),
                buffers: &[],
            },
            fragment: Some(wgpu::FragmentState {
                module: &shader,
                entry_point: Some("fs"),
                compilation_options: Default::default(),
                targets: &[Some(wgpu::ColorTargetState {
                    format,
                    blend: Some(wgpu::BlendState::ALPHA_BLENDING),
                    write_mask: wgpu::ColorWrites::ALL,
                })],
            }),
            primitive: wgpu::PrimitiveState {
                topology: wgpu::PrimitiveTopology::TriangleStrip,
                ..Default::default()
            },
            depth_stencil: None,
            multisample: Default::default(),
            multiview_mask: None,
            cache,
        });
        let uniform = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("label"),
            size: std::mem::size_of::<Place>() as u64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        Self {
            pipeline,
            layout,
            uniform,
            shown: None,
        }
    }

    /// Show `label` in letters of `pixels`, its ground and ink in `colors`, in a window of
    /// `window` pixels from the next frame on. Returns where it lies, and whether that changes
    /// what the window shows.
    pub(crate) fn set(
        &mut self,
        (device, queue): (&wgpu::Device, &wgpu::Queue),
        raster: &mut TextRasterizer,
        label: &Label,
        (pixels, colors): (f32, [[u8; 3]; 2]),
        window: [u32; 2],
    ) -> Result<([f32; 4], bool), TextError> {
        let look = Look {
            text: label.text.clone(),
            note: label.note.clone(),
            caret: label.caret,
            pixels,
            colors,
        };
        let kept = self.shown.take().filter(|shown| shown.look == look);
        let (size, bind, before) = if let Some(shown) = kept {
            (shown.size, shown.bind, Some(shown.place))
        } else {
            let picture = look.draw(raster)?;
            (picture.size, self.upload(device, queue, &picture), None)
        };
        #[allow(clippy::cast_precision_loss)] // Pixels of a window.
        let ([width, height], window) = (
            size.map(|side| side as f32),
            window.map(|side| side.max(1) as f32),
        );
        // On whole pixels and inside the window.
        let at = |middle: f32, side: f32, room: f32| {
            (middle - side / 2.0).round().min(room - side).max(0.0)
        };
        let left = at(label.middle[0], width, window[0]);
        let top = at(label.middle[1], height, window[1]);
        let place = Place {
            corners: [
                (left / window[0]).mul_add(2.0, -1.0),
                (top / window[1]).mul_add(-2.0, 1.0),
                ((left + width) / window[0]).mul_add(2.0, -1.0),
                ((top + height) / window[1]).mul_add(-2.0, 1.0),
            ],
            size: [width, height],
            opacity: label.opacity.clamp(0.0, 1.0),
            padding: 0.0,
        };
        let changed = before != Some(place);
        if changed {
            queue.write_buffer(&self.uniform, 0, bytemuck::bytes_of(&place));
        }
        self.shown = Some(Shown {
            look,
            size,
            bind,
            place,
        });
        Ok(([left, top, width, height], changed))
    }

    fn upload(
        &self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        picture: &Picture,
    ) -> wgpu::BindGroup {
        let size = wgpu::Extent3d {
            width: picture.size[0],
            height: picture.size[1],
            depth_or_array_layers: 1,
        };
        let texture = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("label"),
            size,
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8UnormSrgb,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        });
        queue.write_texture(
            texture.as_image_copy(),
            &picture.texels,
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(picture.size[0] * 4),
                rows_per_image: None,
            },
            size,
        );
        device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("label"),
            layout: &self.layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(
                        &texture.create_view(&Default::default()),
                    ),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: self.uniform.as_entire_binding(),
                },
            ],
        })
    }

    /// Show none from the next frame on. Whether one was shown.
    pub(crate) fn clear(&mut self) -> bool {
        self.shown.take().is_some()
    }

    pub(crate) fn draw(&self, pass: &mut wgpu::RenderPass<'_>) {
        if let Some(shown) = &self.shown {
            pass.set_pipeline(&self.pipeline);
            pass.set_bind_group(0, &shown.bind, &[]);
            pass.draw(0..4, 0..1);
        }
    }
}

const SHADER: &str = r"
struct Place { corners: vec4<f32>, size: vec2<f32>, opacity: f32, padding: f32 }
@group(0) @binding(0) var picture: texture_2d<f32>;
@group(0) @binding(1) var<uniform> place: Place;
struct Corner { @builtin(position) position: vec4<f32>, @location(0) texel: vec2<f32> }
@vertex fn vs(@builtin(vertex_index) index: u32) -> Corner {
    let at = vec2<f32>(f32(index & 1u), f32(index >> 1u));
    var corner: Corner;
    corner.position = vec4<f32>(mix(place.corners.xy, place.corners.zw, at), 0.0, 1.0);
    corner.texel = at * place.size;
    return corner;
}
@fragment fn fs(corner: Corner) -> @location(0) vec4<f32> {
    let color = textureLoad(picture, vec2<i32>(corner.texel), 0);
    return vec4<f32>(color.rgb, color.a * place.opacity);
}
";

#[cfg(test)]
mod tests {
    use super::*;

    fn look(text: &str, note: Option<&str>, caret: Option<usize>) -> Look {
        Look {
            text: text.into(),
            note: note.map(Into::into),
            caret,
            pixels: 14.0,
            colors: [[0, 0, 0], [255, 255, 255]],
        }
    }

    #[test]
    fn a_label_is_a_box_with_its_text_note_and_cursor() {
        let mut raster = TextRasterizer::bundled().unwrap();
        let mut draw = |look: Look| look.draw(&mut raster).unwrap();
        let plain = draw(look("125 % · 20 px", None, None));
        let noted = draw(look("125 % · 20 px", Some("your limit"), None));
        assert_eq!(plain.size[0], noted.size[0]);
        assert!(plain.size[1] < noted.size[1]);
        let texel = |picture: &Picture, x: u32, y: u32| {
            let at = ((y * picture.size[0] + x) * 4) as usize;
            <[u8; 4]>::try_from(&picture.texels[at..at + 4]).unwrap()
        };
        assert_eq!(texel(&plain, 0, 0)[3], 0, "round corners");
        assert_eq!(texel(&plain, plain.size[0] / 2, 3), [0, 0, 0, 245]);
        let bright = |picture: &Picture| {
            picture
                .texels
                .as_chunks::<4>()
                .0
                .iter()
                .filter(|texel| texel[0] > 200)
                .count()
        };
        assert!(bright(&plain) > 50);
        // A cursor at the end is a line as high as the text.
        let typed = draw(look("125 % · 20 px", None, Some("125 % · 20 px".len())));
        assert!(bright(&typed) >= bright(&plain) + 14);
    }

    #[test]
    fn the_label_shader_validates() {
        let module = wgpu::naga::front::wgsl::parse_str(SHADER).unwrap();
        wgpu::naga::valid::Validator::new(
            wgpu::naga::valid::ValidationFlags::all(),
            wgpu::naga::valid::Capabilities::empty(),
        )
        .validate(&module)
        .unwrap();
    }
}
