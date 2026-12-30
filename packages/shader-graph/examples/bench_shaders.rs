//! Measures looks on this machine's GPU:
//!
//! ```text
//! cargo run --release -p bmux_shader_graph --example bench_shaders -- [SHADER] [PRESET...] \
//!     [--size 3840x2160]... [--passes] [--lighter]
//! ```

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use bmux_gpu::{ContextOptions, GpuContext};
use bmux_render_policy::AdapterRequest;
use bmux_render_shaders::{Catalog, Limits, ShaderPackage};
use bmux_shader_graph::bench;

fn main() -> Result<(), String> {
    let mut sizes: Vec<[u32; 2]> = Vec::new();
    let mut names = Vec::new();
    let (mut passes, mut lighter) = (false, false);
    let mut words = std::env::args().skip(1);
    while let Some(word) = words.next() {
        match word.as_str() {
            "--passes" => passes = true,
            "--lighter" => lighter = true,
            "--size" => {
                let size = words.next().unwrap_or_default();
                let parsed = size
                    .split_once('x')
                    .and_then(|(width, height)| Some([width.parse().ok()?, height.parse().ok()?]));
                sizes.push(parsed.ok_or("--size takes WIDTHxHEIGHT")?);
            }
            _ => names.push(word),
        }
    }
    if sizes.is_empty() {
        sizes = vec![[1920, 1080], [3840, 2160]];
    }
    let shader = if names.is_empty() {
        "crt".to_owned()
    } else {
        names.remove(0)
    };
    let path = PathBuf::from(&shader);
    let package = if path.exists() {
        ShaderPackage::load(&path, &Limits::default())
    } else {
        Catalog::default().load(&shader)
    };
    let package = Arc::new(package.map_err(|error| error.to_string())?);
    let looks: Vec<Option<String>> = if !names.is_empty() {
        names.into_iter().map(Some).collect()
    } else if package.manifest.presets.is_empty() {
        vec![None]
    } else {
        package.manifest.presets.keys().cloned().map(Some).collect()
    };
    let context = GpuContext::create(&AdapterRequest::default(), &ContextOptions::default(), None)
        .map_err(|error| error.to_string())?
        .context;
    println!("{}\n{}", context.info().name, bench::HEADER);
    for size in sizes {
        for look in &looks {
            let (values, problems) = package.values(look.as_deref(), &BTreeMap::new(), false);
            if !problems.is_empty() {
                return Err(problems.join("; "));
            }
            let preset = look
                .as_ref()
                .and_then(|look| package.manifest.presets.get(look));
            let mut animation = package.manifest.animation;
            if let Some(preset) = preset {
                animation = animation.layered(preset.animation);
            }
            let mode = animation.resolve().mode;
            let measured = bench::measure(&context, &package, &values, lighter, size, mode)?;
            print!(
                "{}",
                bench::table(look.as_deref().unwrap_or(&shader), &measured)
            );
            if passes {
                println!("    {:.2?}", measured.passes);
            }
        }
    }
    Ok(())
}
