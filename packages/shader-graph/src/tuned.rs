//! Pipelines with an effect's parameters built in, which take the GPU a fifth less time than
//! those that read them. They are made on a thread once the values have stayed as they are for a
//! while: until then, and where it cannot be done, the program's own draw the same.

use std::sync::Arc;
use std::sync::mpsc::{Receiver, TryRecvError, channel};
use std::thread::JoinHandle;

use bmux_gpu::GpuContext;
use bmux_render_shaders::ParameterValues;

use crate::Program;

/// Frames in a row with the same values before it is worth the work: somebody may be turning
/// them.
const STEADY: u32 = 30;
/// Frames that pipelines nobody uses are kept for.
const KEPT_FRAMES: u64 = 600;

pub type Pipelines = Arc<Vec<Option<wgpu::RenderPipeline>>>;

/// A program with values, as bytes.
type Key = (u64, Vec<u8>);

struct Tuned {
    key: Key,
    pipelines: Pipelines,
    seen: u64,
}

struct Building {
    key: Key,
    done: Receiver<Pipelines>,
    thread: Option<JoinHandle<()>>,
}

#[derive(Default)]
pub struct Tuner {
    tuned: Vec<Tuned>,
    /// One at a time.
    building: Option<Building>,
}

impl Tuner {
    pub fn has(&self, program: u64, values: &[u8]) -> bool {
        self.tuned
            .iter()
            .any(|one| one.key.0 == program && one.key.1 == values)
    }

    /// Takes in what was built, and forgets what no frame used for long.
    pub fn collect(&mut self, frame: u64) {
        self.tuned.retain(|one| one.seen + KEPT_FRAMES > frame);
        let Some(building) = &self.building else {
            return;
        };
        let pipelines = match building.done.try_recv() {
            Ok(pipelines) => pipelines,
            Err(TryRecvError::Empty) => return,
            // It gave up. It would again, so the program's own stay.
            Err(TryRecvError::Disconnected) => Arc::default(),
        };
        if let Some(mut building) = self.building.take() {
            self.tuned.push(Tuned {
                key: std::mem::take(&mut building.key),
                pipelines,
                seen: frame,
            });
        }
    }

    /// The pipelines of `program` for these values, which have stayed the same for `steady`
    /// frames.
    pub fn of(
        &mut self,
        context: &GpuContext,
        program: &Arc<Program>,
        (values, bytes): (&ParameterValues, &[u8]),
        active: &[bool],
        (steady, frame): (u32, u64),
    ) -> Option<Pipelines> {
        let is = |key: &Key| key.0 == program.id && key.1 == bytes;
        if let Some(one) = self.tuned.iter_mut().find(|one| is(&one.key)) {
            one.seen = frame;
            return Some(Arc::clone(&one.pipelines));
        }
        if steady < STEADY || self.building.is_some() {
            return None;
        }
        let (sender, done) = channel();
        let work = {
            let (context, program) = (context.clone(), Arc::clone(program));
            let (values, active) = (values.clone(), active.to_vec());
            move || {
                let _ = sender.send(Arc::new(program.with_values(&context, &values, &active)));
            }
        };
        // Without a thread the sender is gone, which counts as giving up.
        let thread = std::thread::Builder::new()
            .name("shader-tune".into())
            .spawn(work)
            .ok();
        self.building = Some(Building {
            key: (program.id, bytes.to_vec()),
            done,
            thread,
        });
        None
    }
}

impl Drop for Building {
    /// The driver must not be unloaded under the thread.
    fn drop(&mut self) {
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}
