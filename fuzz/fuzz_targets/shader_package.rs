//! Shader files from anywhere: loading one ends with WGSL that naga accepts or with a message,
//! never with a panic, an overflowed stack or memory without bound. The first byte picks what
//! the rest is.
#![no_main]

use std::collections::BTreeMap;

use bmux_render_shaders::{Limits, Origin, ShaderPackage};
use libfuzzer_sys::fuzz_target;

const EFFECT: &str = "fn effect(pixel: FxPixel) -> vec4<f32> { return vec4<f32>(1.0); }";

fuzz_target!(|data: &[u8]| {
    let Some((kind, rest)) = data.split_first() else {
        return;
    };
    let limits = Limits::default();
    let package = match *kind {
        b'g' => ShaderPackage::from_source("a.glsl", rest.to_vec(), Origin::Memory, &limits),
        b'w' => ShaderPackage::from_source("a.wgsl", rest.to_vec(), Origin::Memory, &limits),
        _ => {
            let files = BTreeMap::from([
                ("shader.toml".to_owned(), rest.to_vec()),
                ("a.wgsl".to_owned(), EFFECT.into()),
            ]);
            ShaderPackage::from_files(&files, Origin::Memory, &limits)
        }
    };
    if let Ok(package) = package {
        assert_eq!(package.passes.len(), package.manifest.passes.len());
        let (values, _) = package.values(None, &BTreeMap::new(), true);
        assert_eq!(values.to_bytes(&package.manifest.parameters).len() % 16, 0);
    }
});
