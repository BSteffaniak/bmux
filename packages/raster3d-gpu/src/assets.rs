//! Meshes and textures kept on the GPU from frame to frame.

use std::collections::BTreeMap;

use bmux_gpu::wgpu;
use bmux_gpu::wgpu::util::DeviceExt as _;
use bmux_tui_components::raster3d::{AssetKey, MeshRef, Shading, TextureRef};
use bmux_tui_components::world::Vec3;

use crate::words::{packed, word};

/// A mesh vertex: position and normal (`f32` each), and colour.
pub const VERTEX_WORDS: usize = 7;

/// Bytes of meshes and textures kept unless told otherwise.
const BUDGET: u64 = 256 << 20;

/// A mesh on the GPU: its vertices, then its indices, in one buffer.
///
/// A vertex holds what its triangle makes of it (the face's colour, the face's normal where it
/// is lit flat), so vertices are shared only where all of that is the same.
#[derive(Debug, Clone)]
pub struct MeshBuffers {
    pub key: AssetKey,
    pub buffer: wgpu::Buffer,
    pub indices_at: u64,
    pub indices: u32,
}

#[derive(Debug)]
enum Kept {
    /// `None` when no triangle of it can ever show.
    Mesh(Option<MeshBuffers>),
    Texture(wgpu::BindGroup),
}

#[derive(Debug)]
struct Entry {
    version: u64,
    kept: Kept,
    bytes: u64,
    used: u64,
}

/// Meshes and textures by identity. The ones not drawn for the longest go first when there are
/// more than the budget allows; those of the frame being prepared never do.
#[derive(Debug)]
pub struct Assets {
    device: wgpu::Device,
    queue: wgpu::Queue,
    texture_layout: wgpu::BindGroupLayout,
    entries: BTreeMap<u64, Entry>,
    bytes: u64,
    pub budget: u64,
    frame: u64,
}

impl Assets {
    pub fn new(device: &wgpu::Device, queue: &wgpu::Queue, layout: wgpu::BindGroupLayout) -> Self {
        Self {
            device: device.clone(),
            queue: queue.clone(),
            texture_layout: layout,
            entries: BTreeMap::new(),
            bytes: 0,
            budget: BUDGET,
            frame: 0,
        }
    }

    pub const fn bytes(&self) -> u64 {
        self.bytes
    }

    /// Start a frame, letting go what the budget has no room for.
    pub fn begin(&mut self) {
        while self.bytes > self.budget {
            let oldest = self
                .entries
                .iter()
                .min_by_key(|(_, entry)| entry.used)
                .map(|(id, _)| *id);
            let Some(entry) = oldest.and_then(|id| self.entries.remove(&id)) else {
                break;
            };
            self.bytes -= entry.bytes;
        }
        self.frame += 1;
    }

    fn find(&mut self, key: AssetKey) -> Option<&Kept> {
        let entry = self
            .entries
            .get_mut(&key.id)
            .filter(|entry| entry.version == key.version)?;
        entry.used = self.frame;
        Some(&entry.kept)
    }

    fn keep(&mut self, key: AssetKey, kept: Kept, bytes: u64) {
        let entry = Entry {
            version: key.version,
            kept,
            bytes,
            used: self.frame,
        };
        self.bytes += bytes;
        if let Some(old) = self.entries.insert(key.id, entry) {
            self.bytes -= old.bytes;
        }
    }

    /// `mesh` on the GPU; `None` when it has nothing to draw.
    pub fn mesh(&mut self, mesh: &MeshRef) -> Result<Option<MeshBuffers>, String> {
        let key = mesh.key();
        if let Some(Kept::Mesh(buffers)) = self.find(key) {
            return Ok(buffers.clone());
        }
        let (vertices, indices) = flatten(mesh);
        let (buffers, size) = if indices.is_empty() {
            (None, 0)
        } else {
            let mut words = vertices;
            let indices_at = words.len() as u64 * 4;
            words.extend_from_slice(&indices);
            let size = words.len() as u64 * 4;
            if size > self.device.limits().max_buffer_size {
                return Err(format!("a mesh of {} triangles", mesh.triangles().len()));
            }
            let buffer = self
                .device
                .create_buffer_init(&wgpu::util::BufferInitDescriptor {
                    label: Some("raster3d mesh"),
                    contents: bytemuck::cast_slice(&words),
                    usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::INDEX,
                });
            let buffers = MeshBuffers {
                key,
                buffer,
                indices_at,
                indices: u32::try_from(indices.len()).unwrap_or(u32::MAX),
            };
            (Some(buffers), size)
        };
        self.keep(key, Kept::Mesh(buffers.clone()), size);
        Ok(buffers)
    }

    /// `texture` on the GPU, bound for the quads' shader. It has at least one texel.
    pub fn texture(&mut self, texture: &TextureRef) -> Result<wgpu::BindGroup, String> {
        let key = texture.key();
        if let Some(Kept::Texture(bound)) = self.find(key) {
            return Ok(bound.clone());
        }
        let size = texture.size();
        let most = self.device.limits().max_texture_dimension_2d;
        if u32::from(size.width.max(size.height)) > most {
            return Err(format!("a texture of {} x {}", size.width, size.height));
        }
        let texels: Vec<u32> = (0..size.height)
            .flat_map(|y| (0..size.width).map(move |x| (x, y)))
            .map(|(x, y)| {
                texture
                    .texel(x, y)
                    .map_or(0, |color| packed([color.r, color.g, color.b, 255]))
            })
            .collect();
        let kept = self.device.create_texture_with_data(
            &self.queue,
            &wgpu::TextureDescriptor {
                label: Some("raster3d texture"),
                size: wgpu::Extent3d {
                    width: u32::from(size.width),
                    height: u32::from(size.height),
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: wgpu::TextureFormat::Rgba8Unorm,
                usage: wgpu::TextureUsages::TEXTURE_BINDING,
                view_formats: &[],
            },
            wgpu::util::TextureDataOrder::LayerMajor,
            bytemuck::cast_slice(&texels),
        );
        let bound = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("raster3d texture"),
            layout: &self.texture_layout,
            entries: &[wgpu::BindGroupEntry {
                binding: 0,
                resource: wgpu::BindingResource::TextureView(
                    &kept.create_view(&wgpu::TextureViewDescriptor::default()),
                ),
            }],
        });
        self.keep(key, Kept::Texture(bound.clone()), texels.len() as u64 * 4);
        Ok(bound)
    }
}

/// The vertices of `mesh` and its triangles' indices, less triangles that never show. Positions
/// are from the middle of its bounds, so that they are as exact as `f32` allows.
fn flatten(mesh: &MeshRef) -> (Vec<u32>, Vec<u32>) {
    let origin = mesh
        .bounding_sphere()
        .map_or(Vec3::ZERO, |(center, _)| center);
    let gouraud = mesh.material().shading == Shading::Gouraud;
    let mut known: BTreeMap<[u32; VERTEX_WORDS], u32> = BTreeMap::new();
    let (mut words, mut indices) = (Vec::new(), Vec::new());
    for triangle in mesh.triangles() {
        let corners = triangle
            .indices
            .map(|index| mesh.vertices().get(index as usize));
        let [Some(a), Some(b), Some(c)] = corners else {
            continue;
        };
        let corners = [a, b, c];
        if !corners.iter().all(|corner| corner.position.is_finite()) {
            continue;
        }
        let Some(face) = (b.position - a.position)
            .cross(c.position - a.position)
            .normalized()
        else {
            continue;
        };
        for corner in corners {
            let at = corner.position - origin;
            let normal = corner.normal.filter(|_| gouraud).unwrap_or(face);
            let color = triangle.color.unwrap_or(corner.color);
            // Adding 0 makes one zero of the two, so that corners compare equal.
            let [px, py, pz, nx, ny, nz] =
                [at.x, at.y, at.z, normal.x, normal.y, normal.z].map(|value| word(value + 0.0));
            let color = packed([color.r, color.g, color.b, 255]);
            let vertex = [px, py, pz, nx, ny, nz, color];
            let next = u32::try_from(known.len()).unwrap_or(u32::MAX);
            let index = *known.entry(vertex).or_insert_with(|| {
                words.extend_from_slice(&vertex);
                next
            });
            indices.push(index);
        }
    }
    (words, indices)
}

#[cfg(test)]
mod tests {
    use super::*;
    use bmux_color::Rgb;
    use bmux_tui_components::raster3d::Mesh;

    #[test]
    fn a_flat_quads_triangles_share_two_corners() {
        let white = Rgb::new(255, 255, 255);
        let mesh = Mesh::cuboid(Vec3::ZERO, Vec3::new(2.0, 2.0, 2.0), white);
        let (vertices, indices) = flatten(&mesh.into());
        assert_eq!(indices.len(), 36);
        assert_eq!(vertices.len() / VERTEX_WORDS, 24);
        assert_eq!(f32::from_bits(vertices[0]).abs(), 1.0, "from its middle");
    }

    #[test]
    fn triangles_that_never_show_are_left_out() {
        let mut mesh = Mesh::new();
        let at = |x: f64| Vec3::new(x, 0.0, 0.0);
        let corners = [at(0.0), at(1.0), at(2.0), at(f64::NAN)]
            .map(|at| mesh.push_vertex(at, Rgb::new(1, 2, 3)));
        mesh.push_triangle([corners[0], corners[1], corners[2]], None);
        mesh.push_triangle([corners[0], corners[1], corners[3]], None);
        assert!(flatten(&mesh.into()).1.is_empty());
    }
}
