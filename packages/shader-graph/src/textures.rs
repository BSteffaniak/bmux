//! Textures of the graph, used again from frame to frame.

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use crate::program::plain;

/// A texture with the views the graph uses: sRGB values as they are.
#[derive(Debug, Clone)]
pub struct Tex {
    /// Tells textures apart, also after one's memory was used again.
    pub id: u64,
    pub texture: wgpu::Texture,
    /// All levels, to read.
    pub view: wgpu::TextureView,
    /// The full-size level, to draw.
    pub target: wgpu::TextureView,
}

impl Tex {
    pub fn new(
        device: &wgpu::Device,
        label: &'static str,
        [width, height]: [u32; 2],
        format: wgpu::TextureFormat,
        levels: u32,
    ) -> Self {
        let plain = plain(format);
        let views = [plain];
        Self::of(device.create_texture(&wgpu::TextureDescriptor {
            label: Some(label),
            size: wgpu::Extent3d {
                width: width.max(1),
                height: height.max(1),
                depth_or_array_layers: 1,
            },
            mip_level_count: levels,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT
                | wgpu::TextureUsages::TEXTURE_BINDING
                | wgpu::TextureUsages::COPY_DST
                | wgpu::TextureUsages::COPY_SRC,
            view_formats: if plain == format { &[] } else { &views },
        }))
    }

    /// `texture`, which allows views of its format without sRGB conversion.
    pub fn of(texture: wgpu::Texture) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let view = texture.create_view(&wgpu::TextureViewDescriptor {
            format: Some(plain(texture.format())),
            ..wgpu::TextureViewDescriptor::default()
        });
        Self {
            id,
            target: Self::level_of(&texture, 0),
            view,
            texture,
        }
    }

    fn level_of(texture: &wgpu::Texture, level: u32) -> wgpu::TextureView {
        texture.create_view(&wgpu::TextureViewDescriptor {
            format: Some(plain(texture.format())),
            base_mip_level: level,
            mip_level_count: Some(1),
            ..wgpu::TextureViewDescriptor::default()
        })
    }

    pub fn level(&self, level: u32) -> wgpu::TextureView {
        Self::level_of(&self.texture, level)
    }

    pub fn size(&self) -> [u32; 2] {
        [self.texture.width(), self.texture.height()]
    }

    pub fn bytes(&self) -> u64 {
        let texel = self.texture.format().block_copy_size(None).unwrap_or(4);
        (0..self.texture.mip_level_count())
            .map(|level| {
                let side = |side: u32| u64::from((side >> level).max(1));
                side(self.texture.width()) * side(self.texture.height()) * u64::from(texel)
            })
            .sum()
    }
}

/// How long an unused texture is kept.
const LIFE: Duration = Duration::from_secs(10);

struct Pooled {
    tex: Tex,
    free: bool,
    used: Instant,
}

/// Textures lent out for a part of a frame.
#[derive(Default)]
pub struct Pool(Vec<Pooled>);

impl Pool {
    /// A texture with unknown content.
    pub fn take(
        &mut self,
        device: &wgpu::Device,
        size: [u32; 2],
        format: wgpu::TextureFormat,
        levels: u32,
    ) -> Tex {
        let found = self.0.iter_mut().find(|one| {
            one.free
                && one.tex.size() == size
                && one.tex.texture.format() == format
                && one.tex.texture.mip_level_count() == levels
        });
        if let Some(one) = found {
            one.free = false;
            return one.tex.clone();
        }
        let tex = Tex::new(device, "shader intermediate", size, format, levels);
        self.0.push(Pooled {
            tex: tex.clone(),
            free: false,
            used: Instant::now(),
        });
        tex
    }

    pub fn give_back(&mut self, tex: &Tex) {
        if let Some(one) = self.0.iter_mut().find(|one| one.tex.id == tex.id) {
            one.free = true;
            one.used = Instant::now();
        }
    }

    /// Drops textures nobody took for a while. Returns when the next is due.
    pub fn release_idle(&mut self, now: Instant) -> Option<Instant> {
        self.0.retain(|one| !one.free || one.used + LIFE > now);
        self.0.iter().map(|one| one.used + LIFE).min()
    }

    pub fn bytes(&self) -> u64 {
        self.0.iter().map(|one| one.tex.bytes()).sum()
    }
}
