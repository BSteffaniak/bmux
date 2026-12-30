//! The shaders a window was asked for last, kept for the next one: it reads and builds them while
//! it connects, and its first picture has them. Only a head start; nothing is lost without it.

use std::path::PathBuf;

use bmux_shaders_plugin_api::shaders_chosen_v1::Choice;
use bmux_shaders_plugin_api::shaders_theme_v1::ThemeShaders;
use serde::{Deserialize, Serialize};

const FILE_NAME: &str = "last-shaders.json";
/// Next to it, while a command switched shaders off: the choice it did that for.
const OFF_NAME: &str = "shaders-off.json";

/// Where windows using `state_dir` keep them.
#[must_use]
pub fn path(state_dir: &std::path::Path) -> PathBuf {
    state_dir.join(FILE_NAME)
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
struct Asked {
    theme: ThemeShaders,
    choice: Choice,
}

#[derive(Debug, Default)]
pub struct Last {
    /// None keeps nothing.
    file: Option<PathBuf>,
    /// What the file says.
    kept: Asked,
    asked: Asked,
}

impl Last {
    /// What is kept in `file`. One that cannot be read says nothing.
    pub fn load(file: PathBuf) -> Self {
        let kept: Asked = std::fs::read(&file)
            .ok()
            .and_then(|text| serde_json::from_slice(&text).ok())
            .unwrap_or_default();
        Self {
            file: Some(file),
            asked: kept.clone(),
            kept,
        }
    }

    pub const fn asked(&self) -> (&ThemeShaders, &Choice) {
        (&self.asked.theme, &self.asked.choice)
    }

    pub fn theme(&mut self, theme: &ThemeShaders) {
        self.asked.theme = theme.clone();
    }

    pub fn choice(&mut self, choice: &Choice) {
        self.asked.choice = choice.clone();
    }

    /// The choice that a command switched off, in this window or one before it.
    pub fn off(&self) -> Option<Choice> {
        let text = std::fs::read(self.file.as_ref()?.with_file_name(OFF_NAME)).ok()?;
        serde_json::from_slice(&text).ok()
    }

    /// A command switched shaders off or on for the choice there is. Kept at once: the window
    /// may not close in good order.
    pub fn set_off(&self, off: bool) -> std::io::Result<()> {
        let Some(file) = &self.file else {
            return Ok(());
        };
        let file = file.with_file_name(OFF_NAME);
        if off {
            return write(&file, &self.asked.choice);
        }
        match std::fs::remove_file(file) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error),
            _ => Ok(()),
        }
    }

    /// Write it, if it is not what the file says.
    pub fn save(&self) -> std::io::Result<()> {
        let Some(file) = self.file.as_ref().filter(|_| self.asked != self.kept) else {
            return Ok(());
        };
        write(file, &self.asked)
    }
}

/// Whole or not at all, also when two windows do it.
pub(super) fn write(file: &std::path::Path, what: &impl Serialize) -> std::io::Result<()> {
    if let Some(directory) = file.parent() {
        std::fs::create_dir_all(directory)?;
    }
    let part = file.with_extension(format!("{}.tmp", std::process::id()));
    std::fs::write(&part, serde_json::to_vec(what)?)?;
    std::fs::rename(part, file)
}
