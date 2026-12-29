//! Rebuilds the renderer of one hidden window again and again, as bterm does when presentation
//! keeps failing, and checks that nothing piles up in the window. On macOS each surface puts a
//! layer into the window's view, and a hidden window gives nothing to draw on.
//!
//! Opens a window (never shown) for a few seconds; no BMUX runtime.
use bmux_tui::{damage::Damage, geometry::Rect, presentation::PresentationState};
use bterm_native_platform::{
    PlatformError, PlatformEvent, WindowApplication, WindowContext, WindowOptions,
};
use bterm_native_renderer::{NativeRenderer, RenderError, RendererOptions};
use std::{error::Error, sync::Arc};

const REBUILDS: usize = 20;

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
