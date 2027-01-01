//! The shaders that come with bmux.

use crate::{Limits, Origin, ShaderError, ShaderPackage};

enum Content {
    /// One WGSL file with its manifest in its header.
    File(&'static str),
    Directory(&'static [(&'static str, &'static [u8])]),
}

macro_rules! file {
    ($name:literal) => {
        (
            $name,
            Content::File(include_str!(concat!("../shaders/", $name, ".wgsl"))),
        )
    };
}

macro_rules! directory {
    ($name:literal: $($file:literal)*) => {
        (
            $name,
            Content::Directory(&[
                $(($file, include_bytes!(concat!("../shaders/", $name, "/", $file)))),*
            ]),
        )
    };
}

/// By name.
const SHADERS: [(&str, Content); 11] = [
    file!("bell-flash"),
    directory!("bloom": "shader.toml" "bright.wgsl" "down.wgsl" "up.wgsl" "add.wgsl"),
    file!("chromatic"),
    file!("color-vision"),
    directory!("crt": "shader.toml" "afterglow.wgsl" "burn.wgsl" "first.wgsl" "down.wgsl" "up.wgsl" "fading.wgsl" "glass.wgsl" "tone.wgsl" "signal.wgsl" "air.wgsl" "bezel.png"),
    file!("cursor-trail"),
    file!("film-grain"),
    file!("focus-dim"),
    file!("pixelate"),
    file!("scanlines"),
    file!("vignette"),
];

/// Names of the shaders that come with bmux.
pub fn names() -> impl Iterator<Item = &'static str> {
    SHADERS.iter().map(|(name, _)| *name)
}

/// Loads a shader that comes with bmux; `None` when there is none of this name.
#[must_use]
pub fn load(name: &str) -> Option<Result<ShaderPackage, ShaderError>> {
    let (name, content) = SHADERS.iter().find(|(known, _)| *known == name)?;
    let limits = Limits::default();
    Some(match content {
        Content::File(source) => ShaderPackage::from_source(
            &format!("{name}.wgsl"),
            source.as_bytes().to_vec(),
            Origin::BuiltIn,
            &limits,
        ),
        Content::Directory(files) => ShaderPackage::from_files(*files, Origin::BuiltIn, &limits),
    })
}

#[cfg(all(test, feature = "translate"))]
mod tests {
    use super::*;

    #[test]
    fn every_shader_loads_under_its_name_without_warnings() {
        for name in names() {
            let package = load(name)
                .unwrap()
                .unwrap_or_else(|error| panic!("{name}: {error}"));
            assert_eq!(package.manifest.name, name);
            assert_eq!(package.warnings, [], "{name}");
            assert!(!package.manifest.description.is_empty(), "{name}");
            for preset in package.manifest.presets.keys() {
                let (_, problems) =
                    package.values(Some(preset), &std::collections::BTreeMap::new(), false);
                assert_eq!(problems, Vec::<String>::new(), "{name} {preset}");
            }
        }
        assert!(names().is_sorted());
        assert!(load("nothing").is_none());
    }

    #[test]
    fn the_crt_has_the_presets_it_promises() {
        let package = load("crt").unwrap().unwrap();
        for preset in [
            "amber",
            "green",
            "white",
            "apple2",
            "vt220",
            "ibm3278",
            "futuristic",
            "subtle",
            "off-axis",
        ] {
            assert!(package.manifest.presets.contains_key(preset), "{preset}");
        }
    }
}
