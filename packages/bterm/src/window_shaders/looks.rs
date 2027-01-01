//! Every way this window can draw its shaders, for a panel to choose from.

use std::collections::BTreeMap;

use bmux_render_shaders::{
    AnimationMode, AnimationOverride, Catalog, ShaderPackage, TargetKind, Value,
};
use bmux_shaders_plugin_api::shaders_watch_v1::Look;

/// Reads and checks every shader, which takes a while. Broken ones are left out.
pub fn all(catalog: &Catalog) -> Vec<Look> {
    let found = catalog.list().into_iter();
    found
        .filter_map(|shader| {
            let package = shader.load().ok()?;
            Some(of(&shader.lasting_name(), &package))
        })
        .flatten()
        .collect()
}

/// A shader as it comes, then with each of its presets.
fn of(name: &str, package: &ShaderPackage) -> Vec<Look> {
    let manifest = &package.manifest;
    let targets: Vec<String> = manifest
        .targets
        .iter()
        .map(|target| match target {
            TargetKind::Window => "window".to_owned(),
            TargetKind::Pane => "pane".to_owned(),
        })
        .collect();
    let look = |preset: Option<&str>, about: &str, animation: AnimationOverride| Look {
        shader: name.to_owned(),
        preset: preset.map(str::to_owned),
        about: about.to_owned(),
        targets: targets.clone(),
        moving: manifest.animation.layered(animation).resolve().mode == AnimationMode::Animated,
        tint: tint(package, preset),
    };
    let plain = look(None, &manifest.description, AnimationOverride::default());
    let presets = manifest
        .presets
        .iter()
        .map(|(name, preset)| look(Some(name), &preset.about, preset.animation));
    std::iter::once(plain).chain(presets).collect()
}

/// The color of a shader that draws in one: those have the parameters `monochrome`, how much of
/// it, and `phosphor_color`.
fn tint(package: &ShaderPackage, preset: Option<&str>) -> String {
    let parameters = &package.manifest.parameters;
    let (values, _) = package.values(preset, &BTreeMap::new(), false);
    let value = |name| values.by_name(parameters, name);
    match (value("monochrome"), value("phosphor_color")) {
        (Some(Value::Float(amount)), Some(Value::Color([red, green, blue, _])))
            if amount >= 0.5 =>
        {
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // 0 to 255.
            let byte = |part: f32| (part.clamp(0.0, 1.0) * 255.0).round() as u8;
            format!("#{:02x}{:02x}{:02x}", byte(red), byte(green), byte(blue))
        }
        _ => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_shader_is_there_plain_and_with_each_preset() {
        let looks = all(&Catalog::default());
        let find = |shader: &str, preset: Option<&str>| {
            looks
                .iter()
                .find(|look| look.shader == shader && look.preset.as_deref() == preset)
                .unwrap()
        };
        assert_eq!(find("crt", Some("amber")).tint, "#ffb000");
        assert!(find("crt", Some("amber")).moving);
        assert!(!find("crt", Some("vt220")).moving);
        assert_eq!(find("crt", None).tint, "");
        assert!(looks.iter().all(|look| !look.targets.is_empty()));
    }
}
