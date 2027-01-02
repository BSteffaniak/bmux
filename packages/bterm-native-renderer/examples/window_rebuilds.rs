//! Rebuilds the renderer of one hidden window again and again, as bterm does when presentation
//! keeps failing, and checks that nothing piles up in the window. On macOS each surface puts a
//! layer into the window's view, and a hidden window gives nothing to draw on.
//!
//! Then resizes the window's surface while another thread keeps giving the same device work, as
//! bterm's start screen and images do. That must not cost the renderer.
//!
//! Opens a window (never shown) for a few seconds; no BMUX runtime.
use bmux_tui::{damage::Damage, geometry::Rect, presentation::PresentationState};
use bterm_native_platform::{
    PlatformError, PlatformEvent, WindowApplication, WindowContext, WindowOptions,
};
use bterm_native_renderer::{NativeRenderer, RenderError, RendererOptions};
use std::{
    error::Error,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

const REBUILDS: usize = 20;
const RESIZES: u32 = 300;
/// The side of the texture the other thread fills, large enough to take the GPU a while.
const SIDE: u32 = 1024;

struct Rebuilds {
    done: bool,
}

fn failed(error: impl std::fmt::Display) -> PlatformError {
    PlatformError::Application(error.to_string())
}

/// One renderer after another on the window of `context`, each asked for a frame.
fn rebuild(context: &WindowContext<'_>) -> Result<(), PlatformError> {
    let metrics = context.metrics();
    let frame = PresentationState::new(Rect::new(0, 0, 80, 24))
        .prepare(Damage::Full, |_| {})
        .ok_or_else(|| failed("no frame"))?;
    let mut covered = 0;
    for at in 1..=REBUILDS {
        let mut renderer = switchy_async::owned::block_on(NativeRenderer::new(
            Arc::new(context.surface_target()),
            RendererOptions {
                size: metrics.physical_size,
                scale_factor: metrics.scale_factor as f32,
                ..RendererOptions::default()
            },
        ))
        .map_err(failed)?;
        if at == 1 {
            println!("{}", renderer.adapter_summary());
        }
        match renderer.present(&frame) {
            Ok(_) => {}
            Err(RenderError::Covered) => covered += 1,
            Err(error) => return Err(failed(error)),
        }
        #[cfg(target_os = "macos")]
        {
            let layers = renderer.layers_in_window();
            println!("rebuild {at}: {layers:?} layers in the window");
            if layers != Some(1) {
                return Err(failed("surfaces leave their layers in the window"));
            }
        }
    }
    println!("{REBUILDS} rebuilds, {covered} of them on a window that could not be seen");
    if cfg!(target_os = "macos") && covered != REBUILDS {
        return Err(failed("a hidden window was not reported as covered"));
    }
    Ok(())
}

/// Give `context` one small thing after another to do, until `done`.
fn keep_busy(context: &bmux_gpu::GpuContext, done: &AtomicBool) {
    let texture = context.device().create_texture(&wgpu::TextureDescriptor {
        label: Some("work of another thread"),
        size: wgpu::Extent3d {
            width: SIDE,
            height: SIDE,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Rgba8Unorm,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
        view_formats: &[],
    });
    let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
    while !done.load(Ordering::Relaxed) {
        let mut encoder = context
            .device()
            .create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
        drop(encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: &view,
                depth_slice: None,
                resolve_target: None,
                ops: wgpu::Operations::default(),
            })],
            ..wgpu::RenderPassDescriptor::default()
        }));
        context.queue().submit([encoder.finish()]);
        std::thread::sleep(std::time::Duration::from_micros(500));
    }
}

/// One renderer resized again and again beside that.
fn resize_beside_other_work(context: &WindowContext<'_>) -> Result<(), PlatformError> {
    let metrics = context.metrics();
    let frame = PresentationState::new(Rect::new(0, 0, 80, 24))
        .prepare(Damage::Full, |_| {})
        .ok_or_else(|| failed("no frame"))?;
    let mut renderer = switchy_async::owned::block_on(NativeRenderer::new(
        Arc::new(context.surface_target()),
        RendererOptions {
            size: metrics.physical_size,
            scale_factor: metrics.scale_factor as f32,
            ..RendererOptions::default()
        },
    ))
    .map_err(failed)?;
    let gpu = renderer.context().clone();
    let done = AtomicBool::new(false);
    let mut later = 0;
    std::thread::scope(|scope| {
        scope.spawn(|| keep_busy(&gpu, &done));
        let result = (0..RESIZES).try_for_each(|at| {
            let mut size = metrics.physical_size;
            size.width -= at % 2;
            renderer.resize(size);
            match renderer.present(&frame) {
                Ok(_) | Err(RenderError::Covered) => Ok(()),
                // Shown by a later frame.
                Err(RenderError::Surface(_)) => {
                    later += 1;
                    Ok(())
                }
                Err(error) => Err(failed(format!("resize {at}: {error}"))),
            }
        });
        done.store(true, Ordering::Relaxed);
        result
    })?;
    println!("{RESIZES} resizes beside other work, {later} of them shown by a later frame");
    Ok(())
}

impl WindowApplication for Rebuilds {
    fn ready_to_show(&self) -> bool {
        false
    }

    fn event(
        &mut self,
        context: &mut WindowContext<'_>,
        event: PlatformEvent,
    ) -> Result<(), PlatformError> {
        if matches!(event, PlatformEvent::Resumed) && !self.done {
            self.done = true;
            rebuild(context)?;
            resize_beside_other_work(context)?;
            context.exit();
        }
        Ok(())
    }
}

fn main() -> Result<(), Box<dyn Error>> {
    bterm_native_platform::run(
        WindowOptions {
            title: "Bterm renderer rebuilds".into(),
            ..WindowOptions::default()
        },
        Rebuilds { done: false },
    )?;
    Ok(())
}
