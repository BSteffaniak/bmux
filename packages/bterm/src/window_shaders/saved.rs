//! Named stacks kept in files: `NAME.toml` in the shader directory's `presets`.

use std::collections::BTreeMap;
use std::path::Path;

use bmux_render_shaders::Preset;

fn is_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || "-_".contains(character))
}

/// The stacks in `directory`, which need not exist. Files that are none are left out.
pub fn load(directory: &Path) -> BTreeMap<String, Preset> {
    let Ok(files) = std::fs::read_dir(directory) else {
        return BTreeMap::new();
    };
    files
        .flatten()
        .filter_map(|file| {
            let path = file.path();
            let name = path.file_stem()?.to_str().filter(|name| is_name(name))?;
            if path.extension()? != "toml" {
                return None;
            }
            let text = std::fs::read_to_string(&path).ok()?;
            match bmux_toml::from_str(&text) {
                Ok(preset) => Some((name.to_owned(), preset)),
                Err(error) => {
                    eprintln!("bterm: {} is no preset: {error}", path.display());
                    None
                }
            }
        })
        .collect()
}

/// Keeps `preset` as `name`, instead of one of that name.
///
/// # Errors
/// The name cannot be a file's, or the file cannot be written.
pub fn save(directory: &Path, name: &str, preset: &Preset) -> Result<(), String> {
    if !is_name(name) {
        return Err(format!(
            "`{name}` cannot name a preset: letters, digits, `-` and `_` can"
        ));
    }
    let text = bmux_toml::to_string_pretty(preset).map_err(|error| error.to_string())?;
    let path = directory.join(format!("{name}.toml"));
    let failed = |error: std::io::Error| format!("{}: {error}", path.display());
    std::fs::create_dir_all(directory).map_err(failed)?;
    // Whole or not at all.
    let part = directory.join(format!(".{name}.toml.part"));
    std::fs::write(&part, text).map_err(failed)?;
    std::fs::rename(&part, &path).map_err(failed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use bmux_render_shaders::{RawValue, StackEntry, TargetSelector};

    #[test]
    fn a_kept_stack_comes_back_and_names_stay_in_the_directory() {
        let directory = bmux_test_tmp::FixtureDir::create("bterm-shader-presets").unwrap();
        let kept = directory.path().join("presets");
        assert!(load(&kept).is_empty());
        let mut entry = StackEntry::new("crt", TargetSelector::FocusedPane);
        entry.preset = Some("amber".into());
        entry
            .params
            .insert("curvature".into(), RawValue::Number(0.1));
        let preset = Preset {
            about: String::new(),
            stack: vec![entry],
        };
        save(&kept, "late", &preset).unwrap();
        for bad in ["", "../late", "a/b", ".hidden"] {
            assert!(save(&kept, bad, &preset).is_err(), "{bad}");
        }
        std::fs::write(kept.join("broken.toml"), "stack = 1").unwrap();
        assert_eq!(load(&kept), [("late".to_owned(), preset)].into());
    }
}
