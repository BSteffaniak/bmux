//! Scenes drawn on the GPU against the CPU's, within the tolerances of `compare`.
//!
//! They need a software Vulkan driver (lavapipe) and fail without one;
//! `BMUX_GPU_TESTS=off` skips them. `BMUX_RASTER3D_GPU=ADAPTER` (as `rendering.adapter`) runs
//! them on another adapter, and `BMUX_RASTER3D_DUMP=DIR` keeps pictures of what failed.

mod support;

use std::sync::Arc;

use bmux_gpu::policy::{AdapterRequest, AdapterSelector, GpuClass};
use bmux_gpu::{ContextOptions, GpuContext};
use bmux_raster3d_gpu::GpuBackend;
use bmux_raster3d_gpu::compare::compare;
use bmux_tui_components::raster3d::{
    CpuBackend, FrameBuffer, Recorder, RenderBackend, RenderSpec, SceneList,
};

fn context() -> Option<GpuContext> {
    let variable = |name| std::env::var(name).ok().filter(|value| !value.is_empty());
    if variable("BMUX_GPU_TESTS").is_some_and(|value| value == "off") {
        return None;
    }
    let request = variable("BMUX_RASTER3D_GPU").map_or_else(
        || AdapterRequest {
            class: GpuClass::Software,
            ..AdapterRequest::default()
        },
        |adapter| AdapterRequest {
            class: GpuClass::Any,
            adapter: AdapterSelector::parse(&adapter),
            ..AdapterRequest::default()
        },
    );
    let context = GpuContext::create(&request, &ContextOptions::default(), None)
        .expect("these tests need a software Vulkan driver (lavapipe); BMUX_GPU_TESTS=off skips")
        .context;
    eprintln!("{}", context.summary());
    Some(context)
}

/// Keep `frame` as a portable pixmap.
fn dump(name: &str, frame: &FrameBuffer, marks: &[(u16, u16)]) {
    let Some(dir) = std::env::var_os("BMUX_RASTER3D_DUMP") else {
        return;
    };
    let size = frame.pixels();
    let mut bytes = format!("P6 {} {} 255\n", size.width, size.height).into_bytes();
    for y in 0..size.height {
        for x in 0..size.width {
            let color = frame.pixel(x, y).expect("a pixel");
            if marks.is_empty() {
                bytes.extend([color.r, color.g, color.b]);
            } else if marks.contains(&(x, y)) {
                bytes.extend([255, 0, 0]);
            } else {
                bytes.extend([color.r / 4, color.g / 4, color.b / 4]);
            }
        }
    }
    std::fs::write(std::path::Path::new(&dir).join(name), bytes).expect("written");
}

/// Draw `scene` both ways and say how they differ, if too much.
fn disagreement(gpu: &mut GpuBackend, scene: &Arc<SceneList>, name: &str) -> Option<String> {
    let spec = RenderSpec::new().frame();
    let reference = CpuBackend::new().render(scene, &spec).expect("drawn");
    let drawn = gpu.render(scene, &spec).expect("drawn");
    let (reference, drawn) = (reference.frame().expect("a"), drawn.frame().expect("a"));
    let mut strays = Vec::new();
    let difference =
        compare(reference, drawn, |x, y| strays.push((x, y))).expect("of one size");
    difference.verdict().err().map(|error| {
        dump(&format!("{name}-cpu.ppm"), reference, &[]);
        dump(&format!("{name}-gpu.ppm"), drawn, &[]);
        dump(&format!("{name}-strays.ppm"), reference, &strays);
        format!("{name}: {error}")
    })
}

#[test]
fn the_self_check_passes() {
    let Some(context) = context() else { return };
    let mut gpu = GpuBackend::new(&context);
    bmux_raster3d_gpu::check(&context, &mut gpu).expect("as the CPU draws it");
}

#[test]
fn seeded_scenes_are_the_cpus_within_tolerance() {
    let Some(context) = context() else { return };
    let mut gpu = GpuBackend::new(&context);
    let mut recorder = Recorder::new();
    let mut wrong = Vec::new();
    for (index, (cells, density)) in support::SIZES.into_iter().enumerate() {
        for seed in 0..48 {
            support::scene(seed, cells, density).record(&mut recorder);
            let name = format!("size{index}-seed{seed}");
            wrong.extend(disagreement(&mut gpu, &recorder.finish(), &name));
        }
    }
    assert!(wrong.is_empty(), "{}:\n{}", wrong.len(), wrong.join("\n"));
}
