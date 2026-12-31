//! Real devices. The adapter of `testing` is required, so CI covers every path; others are covered
//! where there are any.

use crate::{
    ContextOptions, CreateError, GpuContext, Health, PassTimes, PipelineCacheFile, ReadbackError,
    ReadbackRing, RetryPolicy, SharedGpu, Unavailable, check_device, enumerate, testing,
};
use bmux_render_policy::{AdapterKind, AdapterRequest, AdapterSelector, GpuClass, GraphicsApi};
use std::time::{Duration, Instant};

fn context() -> GpuContext {
    testing::context(&testing::request())
}

/// Labels must stay off by default: naming an object crashes in Vulkan loaders before 1.4.345
/// (Ubuntu 26.04 has 1.4.341) while another thread makes or drops a device.
#[test]
fn devices_come_and_go_while_others_make_buffers() {
    std::thread::scope(|scope| {
        for _ in 0..4 {
            scope.spawn(|| {
                for _ in 0..8 {
                    let context = context();
                    for _ in 0..500 {
                        drop(context.device().create_buffer(&wgpu::BufferDescriptor {
                            label: Some("one of many"),
                            size: 256,
                            usage: wgpu::BufferUsages::COPY_DST,
                            mapped_at_creation: false,
                        }));
                    }
                }
            });
        }
    });
}

#[test]
fn a_context_is_what_was_asked_for() {
    let context = context();
    let kind = context.kind();
    if cfg!(target_vendor = "apple") {
        assert_eq!(context.info().api, GraphicsApi::Metal);
    } else {
        assert_eq!(kind, AdapterKind::Software);
    }
    assert!(!context.is_lost());
    let warnings = context.warnings();
    assert!(warnings.is_empty(), "it was asked for: {warnings:?}");
    let summary = context.summary();
    assert!(
        summary.contains(&format!("kind={}", kind.name())) && !summary.contains('\n'),
        "{summary}"
    );
    let limits = context.device().limits();
    assert!(limits.max_texture_dimension_2d >= 8192);
    assert_ne!(context.id(), self::context().id());
}

/// The adapter a setting names by index is the one the device is on, on every adapter.
#[test]
fn every_listed_adapter_can_be_picked_and_checks_out() {
    let adapters = enumerate();
    assert!(
        adapters
            .iter()
            .any(|adapter| testing::selector().matches(adapter))
    );
    for (position, adapter) in adapters.iter().enumerate() {
        assert_eq!(adapter.index, position);
        let request = AdapterRequest {
            adapter: Some(AdapterSelector::Index(position)),
            ..AdapterRequest::default()
        };
        match GpuContext::create(&request, &ContextOptions::default(), None) {
            Ok(created) => {
                assert_eq!(created.context.info(), adapter);
                check_device(&created.context).unwrap_or_else(|error| panic!("{adapter}: {error}"));
            }
            // A driver may refuse a device (another process has the GPU), but only the
            // named one may be tried.
            Err(CreateError::Device(error)) => {
                assert!(error.contains(&adapter.name), "{error}");
                eprintln!("{adapter} gives no device: {error}");
            }
            Err(error) => panic!("{adapter}: {error}"),
        }
    }
}

#[test]
fn excluding_everything_leaves_nothing() {
    let request = AdapterRequest {
        exclude: ["vulkan", "metal", "dx12", "gl"]
            .into_iter()
            .filter_map(AdapterSelector::parse)
            .collect(),
        ..AdapterRequest::default()
    };
    let error = GpuContext::create(&request, &ContextOptions::default(), None).unwrap_err();
    assert!(matches!(error, CreateError::NoAdapter(_)), "{error}");
}

fn filled(context: &GpuContext, bytes: &[u8]) -> wgpu::Buffer {
    let buffer = context.device().create_buffer(&wgpu::BufferDescriptor {
        label: None,
        size: bytes.len() as u64,
        usage: wgpu::BufferUsages::COPY_SRC | wgpu::BufferUsages::COPY_DST,
        mapped_at_creation: false,
    });
    context.queue().write_buffer(&buffer, 0, bytes);
    buffer
}

#[test]
fn a_ring_carries_frames_in_order_and_refuses_when_full() {
    let context = context();
    let mut ring = ReadbackRing::<2>::new(&context, "test");
    let send = |ring: &mut ReadbackRing<2>, byte: u8, size: usize| {
        let source = filled(&context, &vec![byte; size]);
        let mut encoder = context
            .device()
            .create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
        let ticket = ring.copy_buffer(&mut encoder, &source, 0, size as u64)?;
        let submission = context.queue().submit([encoder.finish()]);
        ring.submitted(&ticket, submission);
        Some(ticket)
    };
    let wait = Duration::from_secs(10);
    let first = send(&mut ring, 1, 1024).unwrap();
    let second = send(&mut ring, 2, 4096).unwrap();
    assert!(send(&mut ring, 3, 16).is_none(), "both buffers are taken");
    assert_eq!(
        ring.wait(second, wait, |read| read.to_vec()),
        Ok(vec![2; 4096])
    );
    assert_eq!(
        ring.wait(first, wait, |read| read.to_vec()),
        Ok(vec![1; 1024])
    );
    // A smaller result reuses a larger buffer without its old bytes.
    let small = send(&mut ring, 4, 16).unwrap();
    let mut pending = Some(small);
    while let Some(ticket) = pending.take() {
        match ring.take(ticket, |read| read.to_vec()).unwrap() {
            Ok(bytes) => assert_eq!(bytes, vec![4; 16]),
            Err(ticket) => pending = Some(ticket),
        }
    }
    // Discarded results give their buffers back, once the GPU is done with them.
    for byte in 0..8 {
        assert!(ring.has_room());
        let [one, other] = [(); 2].map(|()| send(&mut ring, byte, 64).unwrap());
        assert!(!ring.has_room(), "both are taken");
        ring.discard(one);
        ring.discard(other);
        context
            .device()
            .poll(wgpu::PollType::wait_indefinitely())
            .unwrap();
    }
}

/// Whoever polls a device takes every finished answer, others' too, and passes them on a moment
/// after the others' waits have ended.
#[test]
fn answers_taken_by_another_thread_are_waited_for() {
    let context = context();
    std::thread::scope(|scope| {
        for byte in 0..4 {
            let context = &context;
            scope.spawn(move || {
                let mut ring = ReadbackRing::<1>::new(context, "one of many");
                let source = filled(context, &[byte; 64]);
                for round in 0..500 {
                    let mut encoder = context
                        .device()
                        .create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
                    let ticket = ring
                        .copy_buffer(&mut encoder, &source, 0, 64)
                        .expect("a free buffer");
                    let submission = context.queue().submit([encoder.finish()]);
                    ring.submitted(&ticket, submission);
                    let read = ring.wait(ticket, Duration::from_secs(20), |read| read.to_vec());
                    assert_eq!(read, Ok(vec![byte; 64]), "round {round}");
                }
            });
        }
    });
}

#[test]
fn a_ticket_works_once_and_only_on_its_ring() {
    let context = context();
    let mut one = ReadbackRing::<1>::new(&context, "one");
    let mut other = ReadbackRing::<1>::new(&context, "other");
    let source = filled(&context, &[7; 16]);
    let mut encoder = context
        .device()
        .create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
    let ticket = one.copy_buffer(&mut encoder, &source, 0, 16).unwrap();
    let taken = other.take(ticket, |_| ());
    assert_eq!(taken.unwrap_err(), ReadbackError::Unknown);
}

/// A lost device is noticed, not used again, and replaced after the wait.
#[test]
fn a_lost_device_is_replaced_later() {
    let gpu = SharedGpu::new(RetryPolicy {
        first: Duration::from_millis(50),
        attempts: 3,
        ..RetryPolicy::default()
    });
    assert_eq!(gpu.health(), Health::Unused);
    let acquire = || gpu.acquire("test", &testing::request(), &ContextOptions::default());
    let first = acquire().unwrap();
    assert_eq!(
        acquire().unwrap().id(),
        first.id(),
        "one device for everyone"
    );
    assert_eq!(gpu.health(), Health::Ready);

    first.device().destroy();
    let _ = first.device().poll(wgpu::PollType::wait_indefinitely());
    assert!(first.is_lost());
    assert!(first.lost_reason().is_some());
    assert!(gpu.current().is_none());
    assert!(matches!(acquire(), Err(Unavailable::RetryIn(..))));
    assert!(matches!(gpu.health(), Health::Waiting(..)));
    std::thread::sleep(Duration::from_millis(60));
    let second = acquire().unwrap();
    assert_ne!(second.id(), first.id());
    check_device(&second).unwrap();

    // It keeps failing: after three failures the session goes on without it.
    second.device().destroy();
    let _ = second.device().poll(wgpu::PollType::wait_indefinitely());
    drop(second);
    assert!(gpu.current().is_none());
    std::thread::sleep(Duration::from_millis(110));
    let third = acquire().unwrap();
    third.device().destroy();
    let _ = third.device().poll(wgpu::PollType::wait_indefinitely());
    assert!(matches!(acquire(), Err(Unavailable::GivenUp(_))));
    gpu.reset();
    assert!(acquire().is_ok());
}

/// A device that stopped answering is given up by the renderer that noticed, for all.
#[test]
fn an_abandoned_device_is_lost_to_every_holder() {
    let gpu = SharedGpu::new(RetryPolicy::default());
    let options = ContextOptions::default();
    let one = gpu.acquire("one", &testing::request(), &options).unwrap();
    let other = gpu.acquire("other", &testing::request(), &options).unwrap();
    assert_eq!(gpu.failures(), 0);
    one.abandon("it hangs");
    assert!(other.is_lost());
    assert_eq!(other.lost_reason().as_deref(), Some("it hangs"));
    assert_eq!(gpu.failures(), 1);
    assert!(matches!(
        gpu.acquire("one", &testing::request(), &options),
        Err(Unavailable::RetryIn(..))
    ));
}

#[test]
fn a_failed_self_check_keeps_one_renderer_off_the_gpu() {
    let gpu = SharedGpu::new(RetryPolicy::default());
    let options = ContextOptions::default();
    let context = gpu.acquire("wrong", &testing::request(), &options).unwrap();
    let failed = gpu.self_check("wrong", &context, |_| Err("3 pixels differ".into()));
    assert_eq!(
        failed,
        Err(Unavailable::CheckFailed("3 pixels differ".into()))
    );
    // Not run again, and refused from here on.
    assert!(gpu.self_check("wrong", &context, |_| Ok(())).is_err());
    assert!(gpu.acquire("wrong", &testing::request(), &options).is_err());
    // A panic in a check is a failure, not a crash.
    assert!(
        gpu.self_check("panics", &context, |_| panic!("boom"))
            .is_err()
    );
    // Another renderer keeps the device.
    gpu.self_check("right", &context, check_device).unwrap();
    assert!(gpu.acquire("right", &testing::request(), &options).is_ok());
    assert_eq!(gpu.checks().len(), 3);
}

/// Settings that rule out the shared adapter get a context of their own, or none.
#[test]
fn one_renderers_settings_do_not_bind_another() {
    let gpu = SharedGpu::new(RetryPolicy::default());
    let options = ContextOptions::default();
    let shared = gpu.acquire("first", &testing::request(), &options).unwrap();
    let missing = AdapterRequest {
        adapter: AdapterSelector::parse("no such adapter"),
        ..AdapterRequest::default()
    };
    for _ in 0..2 {
        assert!(matches!(
            gpu.acquire("second", &missing, &options),
            Err(Unavailable::GivenUp(_))
        ));
    }
    let again = gpu.acquire("third", &testing::request(), &options).unwrap();
    assert_eq!(again.id(), shared.id());
    let hardware = AdapterRequest {
        class: GpuClass::Hardware,
        ..AdapterRequest::default()
    };
    if let Ok(context) = gpu.acquire("fourth", &hardware, &options) {
        assert_ne!(context.kind(), AdapterKind::Software);
        // Its own, unless the shared one is hardware too.
        let own = context.id() != shared.id();
        assert_eq!(own, shared.kind() == AdapterKind::Software);
    }
}

#[test]
fn pipelines_are_kept_between_runs() {
    let context = context();
    let directory = bmux_test_tmp::FixtureDir::create("gpu-pipeline-cache").unwrap();
    let Some(cold) = PipelineCacheFile::open(&context, directory.path(), "test") else {
        assert!(!context.granted().pipeline_cache);
        return;
    };
    assert_eq!(cold.loaded_bytes(), 0);
    let shader = context
        .device()
        .create_shader_module(wgpu::ShaderModuleDescriptor {
            label: None,
            source: wgpu::ShaderSource::Wgsl("@compute @workgroup_size(1) fn main() {}".into()),
        });
    let _pipeline = context
        .device()
        .create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
            label: None,
            layout: None,
            module: &shader,
            entry_point: Some("main"),
            compilation_options: wgpu::PipelineCompilationOptions::default(),
            cache: Some(cold.cache()),
        });
    let saved = cold.save().unwrap();
    assert!(saved > 0);
    let warm = PipelineCacheFile::open(&context, directory.path(), "test").unwrap();
    assert_eq!(warm.loaded_bytes(), saved);
    // A damaged file is a cold start.
    std::fs::write(warm.path(), b"bmux-gpu-cache1\nnonsense").unwrap();
    let damaged = PipelineCacheFile::open(&context, directory.path(), "test").unwrap();
    assert_eq!(damaged.loaded_bytes(), 0);
    assert!(context.take_error().is_none());
}

/// A pass that takes the GPU long enough to be still at it when what follows is ready to run.
const SLOW: &str = "
@vertex fn vertex(@builtin(vertex_index) index: u32) -> @builtin(position) vec4<f32> {
    let corner = vec2<f32>(f32((index << 1u) & 2u), f32(index & 2u));
    return vec4<f32>(corner * 2.0 - 1.0, 0.0, 1.0);
}
@fragment fn fragment(@builtin(position) at: vec4<f32>) -> @location(0) vec4<f32> {
    var value = at.x;
    for (var round = 0; round < 100; round++) {
        value = sin(value + at.y);
    }
    return vec4<f32>(value);
}
";

/// Each frame's times are its own: none is missing, and none is what an earlier frame left.
#[test]
fn the_times_of_passes_are_those_of_their_frame() {
    let context = context();
    let Some(mut times) = PassTimes::new(&context, "test", 1) else {
        assert!(!context.granted().timestamps);
        return;
    };
    let device = context.device();
    let format = wgpu::TextureFormat::Rgba8Unorm;
    let view = device
        .create_texture(&wgpu::TextureDescriptor {
            label: None,
            size: wgpu::Extent3d {
                width: 256,
                height: 256,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
            view_formats: &[],
        })
        .create_view(&wgpu::TextureViewDescriptor::default());
    let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: None,
        source: wgpu::ShaderSource::Wgsl(SLOW.into()),
    });
    let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: None,
        layout: None,
        vertex: wgpu::VertexState {
            module: &shader,
            entry_point: None,
            compilation_options: wgpu::PipelineCompilationOptions::default(),
            buffers: &[],
        },
        primitive: wgpu::PrimitiveState::default(),
        depth_stencil: None,
        multisample: wgpu::MultisampleState::default(),
        fragment: Some(wgpu::FragmentState {
            module: &shader,
            entry_point: None,
            compilation_options: wgpu::PipelineCompilationOptions::default(),
            targets: &[Some(format.into())],
        }),
        multiview_mask: None,
        cache: None,
    });
    let mut known = Vec::new();
    let mut drawn = 0;
    let started = Instant::now();
    while known.len() < 24 {
        assert!(started.elapsed() < Duration::from_secs(60), "{known:?}");
        times.poll();
        while let Some(frame) = times.take(|_| true) {
            known.push(frame);
        }
        let Some(queries) = times.queries().filter(|_| drawn < 24) else {
            continue;
        };
        let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
        let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: &view,
                depth_slice: None,
                resolve_target: None,
                ops: wgpu::Operations::default(),
            })],
            timestamp_writes: Some(wgpu::RenderPassTimestampWrites {
                query_set: queries,
                beginning_of_pass_write_index: Some(0),
                end_of_pass_write_index: Some(1),
            }),
            ..Default::default()
        });
        pass.set_pipeline(&pipeline);
        pass.draw(0..3, 0..1);
        drop(pass);
        times.finish(&mut encoder, 1, drawn);
        times.submitted(&context.queue().submit([encoder.finish()]));
        drawn += 1;
    }
    let mut before = (0, 0);
    for (frame, (about, spans)) in known.into_iter().enumerate() {
        assert_eq!(about, frame);
        let [Some(span)] = spans[..] else {
            panic!("frame {frame}: {spans:?}");
        };
        assert!(
            span.ticks() > 0 && span.from > before.0 && span.to > before.1,
            "frame {frame}: {span:?} after {before:?}"
        );
        before = (span.from, span.to);
    }
    assert!(!times.waits());
    assert!(context.take_error().is_none());
}
