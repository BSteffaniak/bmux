//! A device, pictures and frames for the tests.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use bmux_gpu::{ContextOptions, GpuContext, ReadbackRing};
use bmux_render_policy::{AdapterRequest, GpuClass};
use bmux_render_shaders::{
    FrameUniforms, Limits, Origin, ParameterValues, ShaderPackage, ThemeUniforms,
};
use bmux_shader_graph::{Chain, Effect, Frame, Graph, Program, Rect, Region, Shown, Target};

pub const FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba8UnormSrgb;

/// `BMUX_GPU_TESTS=off` skips the tests that need an adapter. Nothing else does: a machine
/// without one fails them.
pub fn context() -> Option<GpuContext> {
    if std::env::var("BMUX_GPU_TESTS").is_ok_and(|value| value == "off") {
        return None;
    }
    let request = AdapterRequest {
        class: GpuClass::Software,
        ..AdapterRequest::default()
    };
    Some(
        GpuContext::create(&request, &ContextOptions::default(), None)
            .expect(
                "these tests need a software Vulkan driver (lavapipe); BMUX_GPU_TESTS=off skips",
            )
            .context,
    )
}

/// Loads a package from its files.
pub fn package(files: &[(&str, &str)]) -> Arc<ShaderPackage> {
    let files: BTreeMap<String, Vec<u8>> = files
        .iter()
        .map(|(name, text)| ((*name).to_owned(), text.as_bytes().to_vec()))
        .collect();
    let limits = Limits::default();
    let package = if files.contains_key("shader.toml") {
        ShaderPackage::from_files(&files, Origin::Memory, &limits)
    } else {
        let (name, bytes) = files.into_iter().next().expect("one file");
        ShaderPackage::from_source(&name, bytes, Origin::Memory, &limits)
    };
    Arc::new(package.unwrap_or_else(|error| panic!("{error}")))
}

pub fn program(context: &GpuContext, package: &Arc<ShaderPackage>) -> Arc<Program> {
    Arc::new(
        Program::build(context, package, FORMAT, None)
            .unwrap_or_else(|error| panic!("{}: {error}", package.manifest.name)),
    )
}

/// The picture's texture, as a window keeps it.
pub fn texture(context: &GpuContext, size: [u32; 2], pixels: &[u8]) -> wgpu::Texture {
    let texture = context.device().create_texture(&wgpu::TextureDescriptor {
        label: Some("picture"),
        size: wgpu::Extent3d {
            width: size[0],
            height: size[1],
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: FORMAT,
        usage: wgpu::TextureUsages::TEXTURE_BINDING
            | wgpu::TextureUsages::COPY_SRC
            | wgpu::TextureUsages::RENDER_ATTACHMENT
            | wgpu::TextureUsages::COPY_DST,
        view_formats: &[wgpu::TextureFormat::Rgba8Unorm],
    });
    write(context, &texture, pixels);
    texture
}

pub fn write(context: &GpuContext, texture: &wgpu::Texture, pixels: &[u8]) {
    context.queue().write_texture(
        texture.as_image_copy(),
        pixels,
        wgpu::TexelCopyBufferLayout {
            offset: 0,
            bytes_per_row: Some(texture.width() * 4),
            rows_per_image: None,
        },
        texture.size(),
    );
}

/// One effect as a test describes it.
pub struct Layered {
    pub id: u64,
    pub program: Arc<Program>,
    pub values: ParameterValues,
    pub lighter: bool,
}

impl Layered {
    pub fn new(context: &GpuContext, id: u64, package: &Arc<ShaderPackage>) -> Self {
        Self::with(context, id, package, None)
    }

    pub fn with(
        context: &GpuContext,
        id: u64,
        package: &Arc<ShaderPackage>,
        preset: Option<&str>,
    ) -> Self {
        let (values, problems) = package.values(preset, &BTreeMap::new(), false);
        assert_eq!(problems, [""; 0]);
        Self {
            id,
            program: program(context, package),
            values,
            lighter: false,
        }
    }
}

pub fn window(size: [u32; 2]) -> Target {
    Target {
        pane: None,
        area: Rect::of_size(size),
        visible: vec![Rect::of_size(size)],
    }
}

/// A graph with the picture it draws over.
pub struct Scene {
    pub context: GpuContext,
    pub graph: Graph,
    pub picture: wgpu::Texture,
    pub theme: ThemeUniforms,
}

impl Scene {
    pub fn new(context: &GpuContext, size: [u32; 2], pixels: &[u8]) -> Self {
        Self {
            context: context.clone(),
            graph: Graph::new(context),
            picture: texture(context, size, pixels),
            theme: ThemeUniforms::default(),
        }
    }

    /// Draws a frame. Any fault the device finds fails the test.
    pub fn frame(
        &mut self,
        chains: &[(Target, &[Layered])],
        uniforms: &FrameUniforms,
        damage: &Region,
    ) -> Option<Shown> {
        let chains: Vec<Chain<'_>> = chains
            .iter()
            .map(|(target, effects)| Chain {
                target: target.clone(),
                effects: effects
                    .iter()
                    .map(|effect| Effect {
                        id: effect.id,
                        program: &effect.program,
                        values: &effect.values,
                        uniforms,
                        lighter: effect.lighter,
                    })
                    .collect(),
            })
            .collect();
        let scope = self
            .context
            .device()
            .push_error_scope(wgpu::ErrorFilter::Validation);
        let mut encoder = self
            .context
            .device()
            .create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
        let shown = self.graph.encode(
            &mut encoder,
            &Frame {
                composition: &self.picture,
                layers: &[],
                theme: &self.theme,
                chains: &chains,
                damage,
            },
        );
        let submission = self.context.queue().submit([encoder.finish()]);
        self.graph.submitted(&submission);
        let error = switchy_async::owned::block_on(scope.pop());
        assert!(error.is_none(), "{}", error.expect("checked"));
        shown
    }

    /// The pixels a window would show.
    pub fn pixels(&mut self, chains: &[(Target, &[Layered])], uniforms: &FrameUniforms) -> Vec<u8> {
        let all = Region::from(Rect::of_size([self.picture.width(), self.picture.height()]));
        let shown = self.frame(chains, uniforms, &all).expect("effects");
        read(&self.context, &shown.texture)
    }
}

pub fn read(context: &GpuContext, texture: &wgpu::Texture) -> Vec<u8> {
    let mut ring = ReadbackRing::<1>::new(context, "test");
    let mut encoder = context
        .device()
        .create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
    let ticket = ring.copy_texture(&mut encoder, texture).expect("a buffer");
    let submission = context.queue().submit([encoder.finish()]);
    ring.submitted(&ticket, submission);
    ring.wait(ticket, Duration::from_secs(30), |read| read.to_vec())
        .expect("the frame")
}

/// Something with edges, flat areas and gradients, different everywhere.
pub fn pattern([width, height]: [u32; 2]) -> Vec<u8> {
    let byte = |value: u32| (value & 255).to_le_bytes()[0];
    (0..height)
        .flat_map(|y| {
            (0..width).flat_map(move |x| {
                let ink = u32::from((x / 3 + y / 5) % 4 == 0) * 200;
                [byte(x * 3 + ink), byte(y * 5 + ink / 2), byte(x ^ y), 255]
            })
        })
        .collect()
}
