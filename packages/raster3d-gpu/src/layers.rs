//! Views drawn into textures that the presenter of this process samples itself.

use std::sync::Arc;
use std::sync::mpsc::{Receiver, RecvTimeoutError, channel};
use std::time::Duration;

use bmux_gpu::{GpuContext, SharedGpu, SharedTexture, wgpu};
use bmux_render_policy::{AdapterRequest, Settings, choose};
use bmux_tui::gpu_layer::GpuContextToken;
use bmux_tui_components::raster3d::{Backend, RenderError, SceneList};

use crate::auto::self_checked;
use crate::backend::{GpuBackend, undrawable};
use crate::provider::allowed;
use crate::renderer::GpuRaster3d;
use crate::targets::{SceneTargets, Wanted};

/// Draws finished views on the presenter's own context, for
/// [`push_gpu_layer`](bmux_tui::paint::PaintCx::push_gpu_layer): nothing is read back or copied.
///
/// They are submitted to the queue the presenter draws on, before it does: that order is all
/// the synchronization they need.
#[derive(Debug)]
pub struct GpuLayers {
    token: GpuContextToken,
    raster: GpuRaster3d,
    /// What each view is drawn into, by its number.
    targets: Vec<SceneTargets>,
}

impl GpuLayers {
    /// On the context `token` names, if it is one of the process's ([`SharedGpu::process`]) and
    /// not lost.
    ///
    /// This compiles the shaders, unless the driver has them.
    ///
    /// # Errors
    ///
    /// * [`RenderError::Unsupported`] if the device cannot draw scenes
    #[must_use]
    pub fn of(token: GpuContextToken) -> Option<Result<Self, RenderError>> {
        let contexts = SharedGpu::process().contexts();
        contexts.iter().find_map(|context| Self::on(context, token))
    }

    /// As [`Self::of`], on `context`.
    ///
    /// # Errors
    ///
    /// * As for [`Self::of`]
    #[must_use]
    pub fn on(context: &GpuContext, token: GpuContextToken) -> Option<Result<Self, RenderError>> {
        if context.is_lost() || GpuContextToken::new(context.id().get()) != token {
            return None;
        }
        Some(GpuRaster3d::new(context).map(|raster| Self {
            token,
            raster,
            targets: Vec::new(),
        }))
    }

    /// Names the context the textures are on.
    #[must_use]
    pub const fn token(&self) -> GpuContextToken {
        self.token
    }

    /// Whether the device is lost. It never comes back: another context takes its place.
    #[must_use]
    pub fn is_lost(&self) -> bool {
        self.raster.context().is_lost()
    }

    /// What draws them.
    pub const fn raster(&mut self) -> &mut GpuRaster3d {
        &mut self.raster
    }

    /// Draw `scene` as view `number`, each pixel the mean of `samples`. The texture stays as it
    /// is for as long as somebody holds it.
    ///
    /// # Errors
    ///
    /// * [`RenderError::Unsupported`] for a scene only the CPU draws, or a device without the
    ///   views a presenter needs
    /// * [`RenderError::DeviceLost`]
    pub fn draw(
        &mut self,
        number: usize,
        scene: &SceneList,
        samples: [u16; 2],
    ) -> Result<Arc<SharedTexture>, RenderError> {
        let context = self.raster.context().clone();
        if context.is_lost() {
            return Err(RenderError::DeviceLost(
                context
                    .lost_reason()
                    .unwrap_or_else(|| "the device was lost".to_owned()),
            ));
        }
        if let Some(why) = undrawable(scene) {
            return Err(RenderError::Unsupported(why.to_owned()));
        }
        while self.targets.len() <= number {
            let targets = SceneTargets::with_samples(&context, samples);
            self.targets.push(targets);
        }
        let targets = &mut self.targets[number];
        if targets.samples() != samples {
            *targets = SceneTargets::with_samples(&context, samples);
        }
        let mut encoder =
            context
                .device()
                .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                    label: Some("raster3d layer"),
                });
        let wanted = Wanted {
            scene: false,
            shown: true,
        };
        self.raster
            .render_into(&mut encoder, scene, targets, wanted)?;
        let submission = context.queue().submit([encoder.finish()]);
        self.raster.submitted(&submission);
        targets.share().ok_or_else(|| {
            RenderError::Unsupported("textures of this device cannot be shared".to_owned())
        })
    }

    /// Let go of what views from `number` on were drawn into.
    pub fn truncate(&mut self, number: usize) {
        self.targets.truncate(number);
    }
}

/// [`GpuLayers`] that never hold up a frame: they are made, checked and shown each new kind of
/// scene on a thread of their own. Until that is done there are no textures, and it says why.
#[derive(Debug)]
pub struct PreparedLayers {
    token: GpuContextToken,
    /// The adapters allowed to draw.
    allowed: Option<AdapterRequest>,
    state: State,
}

#[derive(Debug)]
enum State {
    New,
    /// A worker has them, or makes them.
    Away(Receiver<Result<GpuLayers, String>>),
    Here(Box<GpuLayers>),
    Failed(String),
}

impl PreparedLayers {
    /// For the context `token` names, which nothing is asked of before the first frame, if
    /// `backend` and `settings` (those of [`Consumer::Raster3d`](bmux_render_policy::Consumer))
    /// let its adapter draw scenes. A software adapter is not used unless asked for, as the CPU
    /// is faster by itself.
    #[must_use]
    pub fn new(token: GpuContextToken, backend: &Backend, settings: &Settings) -> Self {
        Self {
            token,
            allowed: allowed(backend, settings),
            state: State::New,
        }
    }

    /// Draw `scenes` as [`GpuLayers::draw`] does, numbered from `0`: all of them or none.
    ///
    /// # Errors
    ///
    /// * Why there are no textures, yet or for this device: show the views another way
    pub fn draw(
        &mut self,
        scenes: &[Arc<SceneList>],
        samples: [u16; 2],
    ) -> Result<Vec<Arc<SharedTexture>>, String> {
        self.settle(Duration::ZERO);
        let ready = |layers: &GpuLayers| {
            layers.is_lost() || scenes.iter().all(|scene| layers.raster.is_ready_for(scene))
        };
        match &mut self.state {
            State::Here(layers) if ready(layers) => scenes
                .iter()
                .enumerate()
                .map(|(number, scene)| layers.draw(number, scene, samples))
                .collect::<Result<_, _>>()
                .map_err(|error| error.to_string()),
            State::Failed(why) => Err(why.clone()),
            State::Away(_) => Err(PREPARING.to_owned()),
            State::New | State::Here(_) => {
                self.prepare(scenes.to_vec(), samples);
                Err(PREPARING.to_owned())
            }
        }
    }

    /// Have a worker do all that takes long for `scenes`.
    fn prepare(&mut self, scenes: Vec<Arc<SceneList>>, samples: [u16; 2]) {
        let (token, allowed) = (self.token, self.allowed.clone());
        let made = match std::mem::replace(&mut self.state, State::New) {
            State::Here(layers) => Some(*layers),
            _ => None,
        };
        let (send, news) = channel();
        let work = move || {
            let mut layers = match made {
                Some(layers) => layers,
                None => checked(token, allowed.as_ref())?,
            };
            for (number, scene) in scenes.iter().enumerate() {
                match layers.draw(number, scene, samples) {
                    // What it cannot draw it says again, at once, whenever it is asked.
                    Ok(_) | Err(RenderError::Unsupported(_)) => {}
                    Err(error) => return Err(error.to_string()),
                }
            }
            Ok(layers)
        };
        let spawned = std::thread::Builder::new()
            .name("raster3d-layers".to_owned())
            // Whoever waited for them may be gone.
            .spawn(move || drop(send.send(work())));
        self.state = match spawned {
            Ok(_) => State::Away(news),
            Err(error) => State::Failed(format!("no thread for it: {error}")),
        };
    }

    /// Wait up to `timeout` for what is being prepared; whether nothing is any more. For tools
    /// and tests: drawing never needs it.
    pub fn settle(&mut self, timeout: Duration) -> bool {
        let State::Away(news) = &self.state else {
            return true;
        };
        self.state = match news.recv_timeout(timeout) {
            Ok(Ok(layers)) => State::Here(Box::new(layers)),
            Ok(Err(why)) => State::Failed(why),
            Err(RecvTimeoutError::Timeout) => return false,
            Err(RecvTimeoutError::Disconnected) => {
                State::Failed("its thread ended early".to_owned())
            }
        };
        true
    }

    /// Let go of what views from `number` on were drawn into.
    pub fn truncate(&mut self, number: usize) {
        if let State::Here(layers) = &mut self.state {
            layers.truncate(number);
        }
    }
}

const PREPARING: &str = "the GPU is being prepared";

/// Layers on the context `token` names, if that draws scenes as the CPU does.
fn checked(token: GpuContextToken, allowed: Option<&AdapterRequest>) -> Result<GpuLayers, String> {
    let shared = SharedGpu::process();
    let contexts = shared.contexts();
    let context = contexts
        .iter()
        .find(|context| GpuContextToken::new(context.id().get()) == token && !context.is_lost())
        .ok_or("the window's GPU is not this process's, or was lost")?;
    let request = allowed.ok_or("only the CPU may draw")?;
    choose(std::slice::from_ref(context.info()), request, |_| true)
        .map_err(|why| format!("the window's GPU may not draw scenes: {why}"))?;
    self_checked(shared, context, || {
        GpuBackend::new(context).map_err(|error| error.to_string())
    })
    .map_err(|unavailable| unavailable.to_string())?;
    GpuLayers::on(context, token)
        .ok_or("the window's GPU was lost")?
        .map_err(|error| error.to_string())
}
